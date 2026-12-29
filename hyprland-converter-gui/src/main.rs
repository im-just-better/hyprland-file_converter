//! A radial file converter that lives in the system tray.
//!
//! Without arguments the app becomes the background daemon. Alt gestures, the
//! tray menu and the command line open the wheels.

use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

mod access;
mod bits;
mod capture;
mod clipboard;
mod convert;
mod daemon;
mod dedupe;
mod desktop;
mod filemanager;
mod gif;
mod gpu;
mod graphics;
mod input;
mod job;
mod kwin;
mod lzw;
mod mesh;
mod model;
mod ncnn;
mod notify;
mod number;
mod obj;
mod old_glibc;
mod outside;
mod picker;
mod ply;
mod polygon;
mod raster;
mod ring;
mod stl;
mod tray;
mod tuning;
mod upscale;
mod upscale_cpu;
mod upscale_image;
mod upscale_video;
mod vulkan;
mod wayland;
mod webp_decode;
mod wheel;
mod window;
mod worker;
mod xkeys;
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
    /// What the daemon becomes when it quits while wheels still run.
    HoldMount,
    /// Prints the graphics card, its driver and how upscaling runs on it.
    Graphics,
    /// Hidden: upscales one file for the program that started it, so that a
    /// driver that crashes ends only this process. See `worker`.
    UpscaleWorker(Vec<OsString>),
    /// Hidden: what `--graphics` runs in, for the same reason.
    GraphicsWorker,
    /// Hidden, in builds for development: upscales a file the way the wheel does.
    #[cfg(debug_assertions)]
    Upscale(upscale::Scale, PathBuf),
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
        Some("--hold-mount") => Ok(Mode::HoldMount),
        Some("--graphics") => Ok(Mode::Graphics),
        Some("--upscale-worker") => Ok(Mode::UpscaleWorker(args[1..].to_vec())),
        Some("--graphics-worker") => Ok(Mode::GraphicsWorker),
        #[cfg(debug_assertions)]
        Some("--upscale") => match (args.get(1).and_then(|arg| arg.to_str()), args.get(2)) {
            (Some("2"), Some(file)) => Ok(Mode::Upscale(upscale::Scale::Two, file.into())),
            (Some("4"), Some(file)) => Ok(Mode::Upscale(upscale::Scale::Four, file.into())),
            _ => Err(CliError::UnknownOption("--upscale".into())),
        },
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

const HELP: &str = "Hyprland Converter\n\nUsage:\n  hyprland-converter [FILE]          Open the wheel for FILE\n  hyprland-converter --wheel [FILE]  Open the radial format wheel\n  hyprland-converter --trigger       Capture the selected file and open the wheel\n  hyprland-converter --links         Open the YouTube link downloader wheel\n  hyprland-converter --pick          Choose a file, then open the wheel\n  hyprland-converter --daemon        Run in the background with a tray icon\n  hyprland-converter --graphics      Show the graphics card and its driver, and test them\n\nWithout arguments the app starts in the background and adds a tray icon.";

/// Tells the user on stderr, and on the desktop when no terminal sees it.
fn report(title: &str, message: &str) {
    eprintln!("hyprland-converter: {message}");
    if !std::io::stderr().is_terminal() {
        notify::notify(title, message);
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
        Mode::HoldMount => {
            daemon::hold_mount();
            Ok(())
        }
        Mode::Graphics => {
            // Ctrl+C in the middle of a test must not look like a driver crash.
            let job = std::sync::Arc::new(job::Job::default());
            job::cancel_on_termination(&job);
            println!("{}", worker::graphics(&job));
            Ok(())
        }
        Mode::UpscaleWorker(args) => worker::leave(worker::run_upscale(&args)),
        Mode::GraphicsWorker => worker::leave(worker::run_graphics()),
        #[cfg(debug_assertions)]
        Mode::Upscale(scale, file) => worker::try_upscale(scale, &file),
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
    let windowless = matches!(
        mode,
        Mode::Daemon
            | Mode::HoldMount
            | Mode::Graphics
            | Mode::UpscaleWorker(_)
            | Mode::GraphicsWorker
            | Mode::Help
    );
    #[cfg(debug_assertions)]
    let windowless = windowless || matches!(mode, Mode::Upscale(..));
    if !windowless {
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
        assert_eq!(parse_mode(&flags(&["--graphics"])), Ok(Mode::Graphics));
        assert!(HELP.contains("--graphics"));
        assert_eq!(parse_mode(&flags(&["-h"])), Ok(Mode::Help));
        assert_eq!(parse_mode(&flags(&["--help"])), Ok(Mode::Help));
        assert_eq!(
            parse_mode(&flags(&["--foo"])),
            Err(CliError::UnknownOption("--foo".into()))
        );
    }

    #[test]
    fn the_hidden_modes_take_what_follows_as_it_is() {
        use std::os::unix::ffi::OsStringExt;
        let odd = OsString::from_vec(b"in-\xff.png".to_vec());
        let mut line = flags(&["--upscale-worker", "auto", "2"]);
        line.push(odd.clone());
        line.push("/out.png".into());
        assert_eq!(
            parse_mode(&line),
            Ok(Mode::UpscaleWorker(line[1..].to_vec()))
        );
        assert_eq!(
            parse_mode(&flags(&["--graphics-worker"])),
            Ok(Mode::GraphicsWorker)
        );
        // Not offered to the user.
        assert!(!HELP.contains("worker"));
        #[cfg(debug_assertions)]
        {
            assert_eq!(
                parse_mode(&flags(&["--upscale", "4", "a.png"])),
                Ok(Mode::Upscale(upscale::Scale::Four, "a.png".into()))
            );
            assert!(parse_mode(&flags(&["--upscale", "3", "a.png"])).is_err());
            assert!(parse_mode(&flags(&["--upscale", "2"])).is_err());
        }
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
