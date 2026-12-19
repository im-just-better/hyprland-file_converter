//! A radial file converter that lives in the system tray.
//!
//! Without arguments the app becomes the background daemon. Alt gestures, the
//! tray menu and the command line open the wheels.

use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::Duration;

mod capture;
mod clipboard;
mod convert;
mod daemon;
mod desktop;
mod filemanager;
mod gif;
mod input;
mod job;
mod kwin;
mod mesh;
mod obj;
mod picker;
mod ply;
mod raster;
mod ring;
mod stl;
mod tray;
mod wayland;
mod wheel;
mod window;
mod youtube;

#[derive(Debug, PartialEq)]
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

/// Why the command line cannot be used.
#[derive(Debug, PartialEq)]
enum CliError {
    UnknownOption(String),
    /// The first file argument and what is wrong with it.
    BadFile(String, String),
}

fn parse_mode(args: &[OsString]) -> Result<Mode, CliError> {
    match args.first().and_then(|arg| arg.to_str()) {
        Some("--wheel") if args.len() == 1 => Ok(Mode::Wheel(None)),
        Some("--wheel") => first_convertible(&args[1..]).map(|path| Mode::Wheel(Some(path))),
        Some("--trigger") => Ok(Mode::Trigger),
        Some("--links") => Ok(Mode::Links),
        Some("--pick") => Ok(Mode::Pick),
        Some("--daemon") => Ok(Mode::Daemon),
        Some("--help") | Some("-h") => Ok(Mode::Help),
        Some(arg) if arg.starts_with('-') => Err(CliError::UnknownOption(arg.to_owned())),
        _ if args.is_empty() => Ok(Mode::Daemon),
        _ => first_convertible(args).map(|path| Mode::Wheel(Some(path))),
    }
}

/// File managers pass the whole selection, of which any file may do.
fn first_convertible(args: &[OsString]) -> Result<PathBuf, CliError> {
    let mut first_problem = None;
    for arg in args {
        let path = PathBuf::from(arg);
        match check_file(&path) {
            Ok(()) => return Ok(path),
            Err(reason) => {
                first_problem
                    .get_or_insert_with(|| CliError::BadFile(path.display().to_string(), reason));
            }
        }
    }
    Err(first_problem.expect("the caller passes at least one file"))
}

fn check_file(path: &Path) -> Result<(), String> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => Err("is a folder".into()),
        Ok(meta) if !meta.is_file() || convert::Kind::from_path(path) == convert::Kind::Other => {
            Err("unsupported file type".into())
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err("no such file".into()),
        Err(err) => {
            // "Permission denied (os error 13)" without the number, in lower case.
            let text = err.to_string();
            let text = text.split(" (os error").next().unwrap_or(&text);
            Err(text.to_lowercase())
        }
    }
}

const HELP: &str = "Hyprland Converter\n\nUsage:\n  hyprland-converter [FILE]          Open the wheel for FILE\n  hyprland-converter --wheel [FILE]  Open the radial format wheel\n  hyprland-converter --trigger       Capture the selected file and open the wheel\n  hyprland-converter --links         Open the YouTube link downloader wheel\n  hyprland-converter --pick          Choose a file, then open the wheel\n  hyprland-converter --daemon        Run in the background with a tray icon\n\nWithout arguments the app starts in the background and adds a tray icon.";

/// File manager actions have no terminal, so the error also goes to the
/// desktop. Gives up after a second when no notification service answers.
fn notify(title: &str, body: &str) {
    let (title, body) = (title.to_owned(), body.to_owned());
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = send_notification(&title, &body);
        let _ = done.send(());
    });
    let _ = finished.recv_timeout(Duration::from_secs(1));
}

fn send_notification(title: &str, body: &str) -> zbus::Result<()> {
    let connection = zbus::blocking::Connection::session()?;
    connection.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            "hyprland-converter",
            0u32,
            "hyprland-converter",
            title,
            body,
            Vec::<&str>::new(),
            std::collections::HashMap::<&str, zbus::zvariant::Value>::new(),
            -1i32,
        ),
    )?;
    Ok(())
}

/// Tells the user on stderr, and on the desktop when no terminal sees it.
fn report(title: &str, message: &str) {
    eprintln!("hyprland-converter: {message}");
    if !std::io::stderr().is_terminal() {
        notify(title, message);
    }
}

/// Reports a file that cannot be converted and ends the program.
fn reject_file(file: &str, reason: &str) -> ! {
    report("Cannot convert this file", &format!("{file}: {reason}"));
    std::process::exit(1);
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
            println!("{HELP}");
            Ok(())
        }
    }
}

/// Tray menu entry point: ask for a file and open the wheel for it.
fn pick_and_open_wheel() -> anyhow::Result<()> {
    let Some(path) = picker::pick_file() else {
        return Ok(());
    };
    // The dialog lets any file through, so say why nothing happens.
    if let Err(reason) = check_file(&path) {
        reject_file(&path.display().to_string(), &reason);
    }
    wheel::run_wheel(Some(path))
}

fn main() -> anyhow::Result<()> {
    // A file argument opens the wheel directly, which also makes the app
    // usable as a file manager custom action: `hyprland_converter_gui %f`.
    // Without arguments the app becomes the tray daemon.
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let mode = match parse_mode(&args) {
        Ok(mode) => mode,
        Err(CliError::UnknownOption(option)) => {
            eprintln!("hyprland-converter: unknown option {option}\n\n{HELP}");
            std::process::exit(2);
        }
        Err(CliError::BadFile(file, reason)) => reject_file(&file, &reason),
    };
    if !matches!(mode, Mode::Daemon | Mode::Help) {
        // Xlib reads thousands of accent combinations at startup, which takes as
        // long as everything else. Links are the only text typed into a wheel.
        // SAFETY: no other threads exist yet.
        unsafe { std::env::set_var("XCOMPOSEFILE", "/dev/null") };
    }
    run_mode(mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn args(list: &[&Path]) -> Vec<OsString> {
        list.iter().map(|arg| arg.as_os_str().to_owned()).collect()
    }

    fn flags(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    fn bad(file: &Path, reason: &str) -> CliError {
        CliError::BadFile(file.display().to_string(), reason.into())
    }

    #[test]
    fn parses_options() {
        assert_eq!(parse_mode(&[]), Ok(Mode::Daemon));
        assert_eq!(parse_mode(&flags(&["--trigger"])), Ok(Mode::Trigger));
        assert_eq!(parse_mode(&flags(&["--wheel"])), Ok(Mode::Wheel(None)));
        assert_eq!(parse_mode(&flags(&["-h"])), Ok(Mode::Help));
        assert_eq!(parse_mode(&flags(&["--help"])), Ok(Mode::Help));
        assert_eq!(
            parse_mode(&flags(&["--foo"])),
            Err(CliError::UnknownOption("--foo".into()))
        );
    }

    #[test]
    fn opens_the_first_convertible_file() {
        let dir = std::env::temp_dir().join(format!(
            "hyprland-converter-main-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("folder")).unwrap();
        let (notes, picture) = (dir.join("notes.txt"), dir.join("a.png"));
        fs::write(&notes, b"x").unwrap();
        fs::write(&picture, b"x").unwrap();
        let missing = dir.join("typo.png");
        let folder = dir.join("folder");

        let wheel = Ok(Mode::Wheel(Some(picture.clone())));
        assert_eq!(parse_mode(&args(&[&picture])), wheel);
        assert_eq!(parse_mode(&args(&[&notes, &picture])), wheel);
        assert_eq!(parse_mode(&args(&[&missing, &folder, &picture])), wheel);
        let mut with_wheel = flags(&["--wheel"]);
        with_wheel.extend(args(&[&notes, &picture]));
        assert_eq!(parse_mode(&with_wheel), wheel);

        // The first argument is the one reported.
        assert_eq!(
            parse_mode(&args(&[&missing])),
            Err(bad(&missing, "no such file"))
        );
        assert_eq!(
            parse_mode(&args(&[&folder, &missing])),
            Err(bad(&folder, "is a folder"))
        );
        assert_eq!(
            parse_mode(&args(&[&notes, &missing])),
            Err(bad(&notes, "unsupported file type"))
        );
        let mut with_wheel = flags(&["--wheel"]);
        with_wheel.extend(args(&[&missing]));
        assert_eq!(parse_mode(&with_wheel), Err(bad(&missing, "no such file")));

        let _ = fs::remove_dir_all(&dir);
    }
}
