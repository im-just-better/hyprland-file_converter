//! Alt-triggered radial format wheel and the background daemon that keeps the
//! app ready at login.
//!
//! Flow:
//!   1. Hyprland binds a long Alt press to `--trigger` and a double-tap to
//!      `--links`.
//!   2. `--trigger` asks the focused file manager to copy its selection, then
//!      reads the file URI from the clipboard.
//!   3. The wheel window opens around the mouse cursor with the target formats
//!      arranged in a ring. Clicking one converts immediately with the default
//!      options and closes the wheel when the file is saved.
//!
//! A double-tap opens the same wheel with a link field in the center instead:
//! paste a YouTube URL, then pick MP3 or MP4 to download it with `yt-dlp`.
//!
//! The app is wheel-only: if no supported file is found, nothing opens.

use crate::{
    ACCENT, BORDER, CARD, ConvertOptions, ERROR, FAINT, Kind, MUTED, SUCCESS, TEXT,
    convert_file_with_progress, extension_of, file_name, human_size,
};
use eframe::egui;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

const WHEEL_SIZE: f32 = 560.0;
const OUTER_RADIUS: f32 = 250.0;
const INNER_RADIUS: f32 = 150.0;
const CENTER_RADIUS: f32 = 132.0;
/// Corner radius of each ring segment, so the choices get soft like my dih
const SEGMENT_RADIUS: f32 = 14.0;
/// Space between neighbouring buttons, in pixels at the middle of the ring.
const SEGMENT_GAP: f32 = 12.0;

const BACKING: egui::Color32 = egui::Color32::WHITE;
const SEGMENT: egui::Color32 = egui::Color32::from_rgb(196, 196, 202);
const SEGMENT_HOVER: egui::Color32 = egui::Color32::from_rgb(51, 51, 56);
const LABEL: egui::Color32 = egui::Color32::from_rgb(39, 39, 42);

const GIF_LENGTHS: [u32; 6] = [3, 5, 10, 15, 30, 60];

// kezdő picsa (lwk cooked ngl ts pmo)

pub fn run_wheel(input: Option<PathBuf>) -> eframe::Result<()> {
    let Some(input) = input.or_else(file_from_clipboard) else {
        return Ok(());
    };
    let kind = Kind::from_path(&input);
    if kind == Kind::Other {
        return Ok(());
    }

    let options = eframe::NativeOptions {
        viewport: wheel_viewport(),
        ..Default::default()
    };

    let wheel = WheelApp::new(input, kind);
    eframe::run_native(
        "Hyprland Converter",
        options,
        Box::new(move |_cc| Box::new(wheel) as Box<dyn eframe::App>),
    )
}

/// Opens the link wheel. The public entry point forwards to the warm daemon so
/// a double-tap does not pay the AppImage start-up cost; daemon children open
/// the window directly.
pub fn run_links() -> eframe::Result<()> {
    if std::env::var_os("HYPR_CONVERTER_DAEMON_CHILD").is_none()
        && ensure_daemon()
        && send_daemon("links")
    {
        return Ok(());
    }
    open_link_wheel()
}

fn open_link_wheel() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: wheel_viewport(),
        ..Default::default()
    };
    let wheel = LinkWheelApp::new();
    eframe::run_native(
        "Hyprland Converter",
        options,
        Box::new(move |_cc| Box::new(wheel) as Box<dyn eframe::App>),
    )
}

fn wheel_viewport() -> egui::ViewportBuilder {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Hyprland Converter")
        .with_app_id("hyprland-converter-wheel")
        .with_inner_size([WHEEL_SIZE, WHEEL_SIZE])
        .with_resizable(false)
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top()
        .with_window_level(egui::WindowLevel::AlwaysOnTop);
    if let Some([x, y]) = wheel_position() {
        viewport = viewport.with_position([x, y]);
    }
    viewport
}

/// Called by the Hyprland bind. Grabs the file selected in the focused file
/// manager and opens the wheel. Does nothing outside a file manager or when no
/// supported file is selected, so a long Alt press never opens a stray window.
pub fn run_trigger() -> eframe::Result<()> {
    let started = Instant::now();
    let Some(title) = focused_file_manager_title() else {
        return Ok(());
    };
    debug_timing("focused file manager", started);

    // Remember the clipboard first: if Ctrl+C did not copy anything (no
    // selection), the old contents must not be converted.
    let before = clipboard_uri_text();
    let mut watch = ClipboardWatch::start();
    send_copy_shortcut();

    let Some(path) = wait_for_selection(
        &title,
        before.as_deref(),
        watch.as_mut(),
        Duration::from_millis(1400),
    ) else {
        return Ok(());
    };
    debug_timing("selection captured", started);

    // The daemon keeps the AppImage mounted and opens the wheel in ~150 ms.
    // Start it on demand if it is not running (e.g. after a logout) so the
    // first Alt press still goes through the warm path.
    if ensure_daemon() && send_daemon(&format!("wheel {}", path.display())) {
        debug_timing("wheel requested", started);
        Ok(())
    } else {
        run_wheel(Some(path))
    }
}

fn debug_timing(label: &str, started: Instant) {
    if std::env::var_os("HYPR_CONVERTER_DEBUG").is_some() {
        eprintln!(
            "wheel trigger: {label} after {} ms",
            started.elapsed().as_millis()
        );
    }
}

/// Long-running background process started at login. It keeps the AppImage
/// mount alive, owns the tray icon, and opens wheel windows on request without
/// a cold start.
pub fn run_daemon() {
    let socket = socket_path();
    // Autostart and the Hyprland start hook can both fire; only keep one.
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

    // Keep the tray handle alive for the whole daemon lifetime.
    let _tray = crate::tray::spawn();

    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let mut buffer = [0_u8; 4096];
        let read = stream.read(&mut buffer).unwrap_or(0);
        let request = String::from_utf8_lossy(&buffer[..read]);
        let request = request.trim();
        if request == "ping" {
            let _ = stream.write_all(b"ok\n");
            let _ = stream.flush();
        } else if request == "quit" {
            break;
        } else if request == "gui" {
            spawn_self(&[]);
        } else if request == "links" {
            spawn_self(&["--links"]);
        } else if let Some(path) = request.strip_prefix("wheel ") {
            spawn_self(&["--wheel", path]);
        }
    }

    let _ = std::fs::remove_file(&socket);
}

pub(crate) fn spawn_self(args: &[&str]) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    match Command::new(exe)
        .args(args)
        .env("HYPR_CONVERTER_DAEMON_CHILD", "1")
        .spawn()
    {
        Ok(mut child) => {
            // Reap the child so the daemon does not collect zombies.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(err) => eprintln!("hyprland-converter daemon: cannot spawn child: {err}"),
    }
}

// ---------------------------------------------------------------------------
// Clipboard / selection capture
// ---------------------------------------------------------------------------

fn focused_file_manager_title() -> Option<String> {
    let output = Command::new("hyprctl")
        .args(["activewindow", "-j"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let value = serde_json::from_slice::<serde_json::Value>(&output.stdout).ok()?;
    let field = |name: &str| value.get(name).and_then(|v| v.as_str()).unwrap_or_default();
    crate::filemanager::is_file_manager(&[field("class"), field("initialClass")])
        .then(|| field("title").to_string())
}

/// Makes the focused file manager copy its current selection to the clipboard.
/// Graphical file managers all implement Ctrl+C as "copy file URI".
fn send_copy_shortcut() {
    let _ = Command::new("hyprctl")
        .args([
            "dispatch",
            "hl.dsp.send_shortcut({ mods = \"CTRL\", key = \"C\" })",
        ])
        .stderr(Stdio::null())
        .status();
    // Give the file manager a head start; wait_for_selection polls quickly after.
    std::thread::sleep(Duration::from_millis(60));
}

/// Notices every new clipboard owner, even one that offers identical contents.
/// That makes converting the same file twice work in file managers whose title
/// does not name the open folder.
struct ClipboardWatch {
    child: std::process::Child,
    events: Receiver<()>,
    copied: bool,
}

impl ClipboardWatch {
    /// Returns `None` when the compositor or `wl-paste` cannot watch.
    fn start() -> Option<Self> {
        let mut child = Command::new("wl-paste")
            .args(["--watch", "echo"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdout = child.stdout.take()?;
        let (sender, events) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if line.is_err() || sender.send(()).is_err() {
                    break;
                }
            }
        });
        let watch = Self {
            child,
            events,
            copied: false,
        };
        // The first event reports the existing clipboard. Without it a later
        // event would be ambiguous, so fall back to comparing contents.
        watch
            .events
            .recv_timeout(Duration::from_millis(300))
            .ok()
            .map(|()| watch)
    }

    fn copied(&mut self) -> bool {
        self.copied |= self.events.try_recv().is_ok();
        self.copied
    }
}

impl Drop for ClipboardWatch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Waits for a fresh selection. The watcher knows for certain whether Ctrl+C
/// copied anything. Without it, a copy is accepted when the clipboard changed or
/// when the file lives in the folder named in the file manager's title (the user
/// re-copied an already-copied file). Stale contents are rejected, so Alt with
/// nothing selected does not convert an old file.
fn wait_for_selection(
    title: &str,
    before: Option<&str>,
    mut watch: Option<&mut ClipboardWatch>,
    timeout: Duration,
) -> Option<PathBuf> {
    let start = Instant::now();
    loop {
        // Check before reading, so the contents are at least as new as the copy.
        let copied = watch.as_mut().map(|watch| watch.copied());
        if copied != Some(false)
            && let Some(text) = clipboard_uri_text()
            && let Some(path) = parse_file_list(&text)
            && (copied == Some(true)
                || before != Some(text.as_str())
                || title_matches_folder(title, &path))
        {
            return Some(path);
        }
        if start.elapsed() >= timeout {
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn title_matches_folder(title: &str, path: &Path) -> bool {
    let title = title.to_lowercase();
    let Some(parent) = path.parent() else {
        return false;
    };
    let folder = parent
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    (!folder.is_empty() && title.contains(&folder))
        || title.contains(&parent.to_string_lossy().to_lowercase())
}

/// Reads plain text from the clipboard. Used by the link wheel for Ctrl+V and
/// the explicit Paste button; `wl-paste` is the reliable path on Wayland.
fn clipboard_text() -> Option<String> {
    for (program, args) in [
        ("wl-paste", vec!["--no-newline"]),
        ("xclip", vec!["-selection", "clipboard", "-o"]),
        ("xsel", vec!["--clipboard", "--output"]),
    ] {
        let Ok(output) = Command::new(program)
            .args(args)
            .stderr(Stdio::null())
            .output()
        else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !text.is_empty() {
            return Some(text);
        }
    }
    None
}

/// Clipboard formats that carry copied files, best first. Every file manager
/// offers at least one; the plain-text entries cover those that only publish
/// paths.
const FILE_FORMATS: &[&str] = &[
    "text/uri-list",
    "x-special/gnome-copied-files",
    "x-special/mate-copied-files",
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
];

fn clipboard_uri_text() -> Option<String> {
    let read = |program: &str, args: &[&str]| {
        let output = Command::new(program)
            .args(args)
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())?;
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        (!text.trim().is_empty()).then_some(text)
    };
    let best = |offered: String| {
        FILE_FORMATS
            .iter()
            .copied()
            .find(|format| offered.lines().any(|line| line.trim() == *format))
    };

    read("wl-paste", &["--list-types"])
        .and_then(best)
        .and_then(|format| read("wl-paste", &["--no-newline", "--type", format]))
        .or_else(|| {
            let format = read("xclip", &["-selection", "clipboard", "-t", "TARGETS", "-o"])
                .and_then(best)?;
            read("xclip", &["-selection", "clipboard", "-t", format, "-o"])
        })
        .or_else(|| read("xsel", &["--clipboard", "--output"]))
}

fn file_from_clipboard() -> Option<PathBuf> {
    clipboard_uri_text().and_then(|text| parse_file_list(&text))
}

fn parse_file_list(text: &str) -> Option<PathBuf> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let candidate = if let Some(rest) = line.strip_prefix("file://") {
            // file://host/path or file:///path
            let path = rest.find('/').map(|index| &rest[index..]).unwrap_or(rest);
            PathBuf::from(percent_decode(path))
        } else {
            PathBuf::from(line)
        };
        // Relative entries are not files: GNOME-style lists start with a bare
        // "copy" or "cut" line.
        if candidate.is_absolute() && candidate.is_file() {
            let kind = Kind::from_path(&candidate);
            if kind != Kind::Other {
                return Some(candidate);
            }
        }
    }
    None
}

/// Picks the first dropped entry that the converter can handle.
fn first_convertible_file(paths: &[PathBuf]) -> Option<(PathBuf, Kind)> {
    paths.iter().find_map(|path| {
        let kind = Kind::from_path(path);
        (path.is_file() && kind != Kind::Other).then(|| (path.clone(), kind))
    })
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = &text[index + 1..index + 3];
            if let Ok(value) = u8::from_str_radix(hex, 16) {
                out.push(value);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// Daemon IPC
// ---------------------------------------------------------------------------

fn socket_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    dir.join("hyprland-converter.sock")
}

pub(crate) fn send_daemon(request: &str) -> bool {
    match UnixStream::connect(socket_path()) {
        Ok(mut stream) => stream.write_all(request.as_bytes()).is_ok(),
        Err(_) => false,
    }
}

fn daemon_alive() -> bool {
    UnixStream::connect(socket_path()).is_ok()
}

/// Makes sure the background daemon is running, starting it detached if needed.
/// Used by `--trigger` so the cold AppImage mount cost is paid once instead of
/// on every Alt press.
fn ensure_daemon() -> bool {
    if daemon_alive() {
        return true;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    if Command::new(exe)
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_err()
    {
        return false;
    }
    for _ in 0..60 {
        if daemon_alive() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    false
}

// ---------------------------------------------------------------------------
// Wheel window
// ---------------------------------------------------------------------------

struct WheelFormat {
    ext: &'static str,
}

enum WheelStatus {
    Idle,
    Running(&'static str),
    Success(String),
    Error(String),
}

struct WheelApp {
    input: PathBuf,
    kind: Kind,
    formats: Vec<WheelFormat>,
    hovered: Option<usize>,
    status: WheelStatus,
    job: Option<Receiver<std::result::Result<PathBuf, String>>>,
    progress: Option<Arc<AtomicU32>>,
    started_at: Option<Instant>,
    done_at: Option<Instant>,
    options: ConvertOptions,
    /// Index of the GIF segment while the length chooser is open.
    choosing_gif: Option<usize>,
    placed: bool,
}

impl WheelApp {
    fn new(input: PathBuf, kind: Kind) -> Self {
        let formats = wheel_formats(&input, kind);
        Self {
            input,
            kind,
            formats,
            hovered: None,
            status: WheelStatus::Idle,
            job: None,
            progress: None,
            started_at: None,
            done_at: None,
            options: ConvertOptions::default(),
            choosing_gif: None,
            placed: false,
        }
    }

    fn start_conversion(&mut self, ctx: &egui::Context, index: usize) {
        if matches!(self.status, WheelStatus::Running(_)) {
            return;
        }
        let Some(format) = self.formats.get(index) else {
            return;
        };
        let ext = format.ext;
        let output = unique_output(&self.input, ext);
        let input = self.input.clone();

        let (tx, rx) = mpsc::channel();
        self.job = Some(rx);
        self.status = WheelStatus::Running(ext);
        self.done_at = None;
        self.choosing_gif = None;
        self.started_at = Some(Instant::now());

        let progress = Arc::new(AtomicU32::new(0));
        self.progress = Some(progress.clone());
        let repaint = ctx.clone();
        let options = self.options;
        std::thread::spawn(move || {
            let reported = progress.clone();
            let callback = move |value: f32| {
                reported.store(
                    (value.clamp(0.0, 1.0) * 1000.0).round() as u32,
                    Ordering::Relaxed,
                );
            };
            let result = convert_file_with_progress(&input, &output, options, &callback)
                .map(|()| output)
                .map_err(|err| format!("{err:#}"));
            progress.store(1000, Ordering::Relaxed);
            let _ = tx.send(result);
            repaint.request_repaint();
        });
    }

    fn poll_job(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.job.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(path)) => {
                self.status = WheelStatus::Success(file_name(&path));
                self.done_at = Some(Instant::now());
            }
            Ok(Err(message)) => {
                self.status = WheelStatus::Error(message);
            }
            Err(TryRecvError::Empty) => {
                self.job = Some(rx);
                ctx.request_repaint_after(Duration::from_millis(80));
            }
            Err(TryRecvError::Disconnected) => {
                self.status = WheelStatus::Error("Conversion stopped unexpectedly.".into());
            }
        }
    }

    fn paint(&mut self, ctx: &egui::Context) {
        let rect = ctx.screen_rect();
        let center = rect.center();
        let painter = ctx.layer_painter(egui::LayerId::background());

        paint_backing(&painter, center);

        let count = self.formats.len();
        let pointer = ctx.input(|i| i.pointer.hover_pos());
        let clicked = ctx.input(|i| i.pointer.primary_clicked());
        // While the GIF length chooser is open the ring is not interactive.
        self.hovered = if self.choosing_gif.is_some() {
            None
        } else {
            pointer.and_then(|pos| segment_at(pos, center, count))
        };
        if std::env::var_os("HYPR_CONVERTER_DEBUG").is_some() && clicked {
            eprintln!(
                "wheel: screen_rect={rect:?} pointer={pointer:?} hovered={:?} clicked={clicked}",
                self.hovered
            );
        }

        if count == 0 {
            painter.circle_filled(center, INNER_RADIUS, CARD);
            painter.text(
                center,
                egui::Align2::CENTER_CENTER,
                "No target formats",
                egui::FontId::proportional(18.0),
                MUTED,
            );
        } else {
            let gap = SEGMENT_GAP / (INNER_RADIUS + OUTER_RADIUS);
            for (index, format) in self.formats.iter().enumerate() {
                let (start, end) = segment_angles(index, count, gap);
                let hovered = self.hovered == Some(index);
                let fill = if hovered { SEGMENT_HOVER } else { SEGMENT };
                paint_rounded_sector(&painter, center, start, end, fill);

                let mid = (start + end) * 0.5;
                let label_pos = center
                    + egui::vec2(mid.cos(), mid.sin()) * ((INNER_RADIUS + OUTER_RADIUS) * 0.5);
                painter.text(
                    label_pos,
                    egui::Align2::CENTER_CENTER,
                    format.ext.to_uppercase(),
                    egui::FontId::proportional(19.0),
                    if hovered { egui::Color32::WHITE } else { LABEL },
                );
            }

            if clicked
                && self.choosing_gif.is_none()
                && let Some(index) = self.hovered
            {
                if needs_gif_length(self.kind, self.formats[index].ext) {
                    self.choosing_gif = Some(index);
                } else {
                    self.start_conversion(ctx, index);
                }
            } else if clicked
                && self.choosing_gif.is_none()
                && center.distance(pointer.unwrap_or(center)) < CENTER_RADIUS
            {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }

        // Center disc.
        painter.circle_filled(center, CENTER_RADIUS, CARD);
        painter.circle_stroke(center, CENTER_RADIUS, egui::Stroke::new(1.0_f32, BORDER));

        let name = file_name(&self.input);
        let short_name = shorten(&name, 22);
        painter.text(
            center + egui::vec2(0.0, -34.0),
            egui::Align2::CENTER_CENTER,
            short_name,
            egui::FontId::proportional(19.0),
            TEXT,
        );
        painter.text(
            center + egui::vec2(0.0, -10.0),
            egui::Align2::CENTER_CENTER,
            format!(
                "{} · {}",
                self.kind.label(),
                human_size(file_size(&self.input))
            ),
            egui::FontId::proportional(11.0),
            MUTED,
        );

        let mut chosen_length = None;
        if let Some(index) = self.choosing_gif {
            painter.text(
                center + egui::vec2(0.0, 10.0),
                egui::Align2::CENTER_CENTER,
                "GIF length",
                egui::FontId::proportional(13.0),
                MUTED,
            );
            for (seconds, pill) in gif_choice_rects(center) {
                let hovered = pointer
                    .and_then(|pos| gif_length_at(pos, center))
                    .is_some_and(|value| value == seconds);
                let fill = if hovered { SEGMENT_HOVER } else { SEGMENT };
                painter.rect_filled(pill, egui::Rounding::same(10.0), fill);
                painter.text(
                    pill.center(),
                    egui::Align2::CENTER_CENTER,
                    format!("{seconds}s"),
                    egui::FontId::proportional(12.5),
                    if hovered { egui::Color32::WHITE } else { LABEL },
                );
                if clicked && hovered {
                    chosen_length = Some(seconds);
                }
            }
            painter.text(
                center + egui::vec2(0.0, 98.0),
                egui::Align2::CENTER_CENTER,
                "Esc to go back",
                egui::FontId::proportional(10.5),
                FAINT,
            );
            // Keep the chooser's index around for the conversion.
            if let Some(seconds) = chosen_length {
                self.options.gif_seconds = seconds;
                self.start_conversion(ctx, index);
            }
        } else {
            match &self.status {
                WheelStatus::Idle => {
                    painter.text(
                        center + egui::vec2(0.0, 24.0),
                        egui::Align2::CENTER_CENTER,
                        "Pick a format",
                        egui::FontId::proportional(13.0),
                        FAINT,
                    );
                    painter.text(
                        center + egui::vec2(0.0, 52.0),
                        egui::Align2::CENTER_CENTER,
                        "Esc to cancel",
                        egui::FontId::proportional(10.5),
                        FAINT,
                    );
                }
                WheelStatus::Running(ext) => {
                    painter.text(
                        center + egui::vec2(0.0, 14.0),
                        egui::Align2::CENTER_CENTER,
                        format!("Converting to {}…", ext.to_uppercase()),
                        egui::FontId::proportional(13.0),
                        ACCENT,
                    );
                    let fraction = self
                        .progress
                        .as_ref()
                        .map(|progress| progress.load(Ordering::Relaxed) as f32 / 1000.0)
                        .unwrap_or(0.0);
                    let bar = egui::Rect::from_center_size(
                        center + egui::vec2(0.0, 40.0),
                        egui::vec2(184.0, 8.0),
                    );
                    let radius = egui::Rounding::same(4.0);
                    painter.rect_filled(bar, radius, BORDER);
                    if fraction > 0.0005 {
                        let fill = egui::Rect::from_min_size(
                            bar.min,
                            egui::vec2(bar.width() * fraction.max(0.02), bar.height()),
                        );
                        painter.rect_filled(fill, radius, ACCENT);
                        painter.text(
                            center + egui::vec2(0.0, 60.0),
                            egui::Align2::CENTER_CENTER,
                            format!("{:>3.0}%", fraction * 100.0),
                            egui::FontId::proportional(10.5),
                            FAINT,
                        );
                    } else {
                        // ffmpeg has not reported its position yet: show a
                        // travelling segment so the UI still feels alive.
                        let elapsed = self
                            .started_at
                            .map(|started| started.elapsed().as_secs_f32())
                            .unwrap_or(0.0);
                        let segment = bar.width() * 0.30;
                        let phase = (elapsed * 0.9).rem_euclid(2.0);
                        let travel = if phase <= 1.0 { phase } else { 2.0 - phase };
                        let x = bar.left() + (bar.width() - segment) * travel;
                        painter.rect_filled(
                            egui::Rect::from_min_size(
                                egui::pos2(x, bar.top()),
                                egui::vec2(segment, bar.height()),
                            ),
                            radius,
                            ACCENT,
                        );
                        painter.text(
                            center + egui::vec2(0.0, 60.0),
                            egui::Align2::CENTER_CENTER,
                            "working…",
                            egui::FontId::proportional(10.5),
                            FAINT,
                        );
                    }
                    ctx.request_repaint_after(Duration::from_millis(50));
                }
                WheelStatus::Success(saved) => {
                    painter.text(
                        center + egui::vec2(0.0, 16.0),
                        egui::Align2::CENTER_CENTER,
                        "Saved",
                        egui::FontId::proportional(14.0),
                        SUCCESS,
                    );
                    let bar = egui::Rect::from_center_size(
                        center + egui::vec2(0.0, 42.0),
                        egui::vec2(184.0, 8.0),
                    );
                    painter.rect_filled(bar, egui::Rounding::same(4.0), SUCCESS);
                    painter.text(
                        center + egui::vec2(0.0, 62.0),
                        egui::Align2::CENTER_CENTER,
                        shorten(saved, 24),
                        egui::FontId::proportional(11.0),
                        MUTED,
                    );
                }
                WheelStatus::Error(message) => {
                    painter.text(
                        center + egui::vec2(0.0, 20.0),
                        egui::Align2::CENTER_CENTER,
                        "Conversion failed",
                        egui::FontId::proportional(13.0),
                        ERROR,
                    );
                    painter.text(
                        center + egui::vec2(0.0, 42.0),
                        egui::Align2::CENTER_CENTER,
                        shorten(message, 34),
                        egui::FontId::proportional(10.0),
                        MUTED,
                    );
                    painter.text(
                        center + egui::vec2(0.0, 62.0),
                        egui::Align2::CENTER_CENTER,
                        "Pick another format to retry",
                        egui::FontId::proportional(10.0),
                        FAINT,
                    );
                }
            }
        }
    }
}

impl eframe::App for WheelApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_job(ctx);

        if !self.placed {
            self.placed = true;
            place_wheel_window();
        }

        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            if self.choosing_gif.take().is_some() {
                // Back out of the GIF length chooser instead of closing.
                ctx.request_repaint();
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(egui::Color32::TRANSPARENT))
            .show(ctx, |ui| {
                ui.painter()
                    .rect_filled(ui.max_rect(), 0.0, egui::Color32::TRANSPARENT);
            });
        self.paint(ctx);

        if let Some(done) = self.done_at
            && done.elapsed() > Duration::from_millis(1100)
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }
}

// ---------------------------------------------------------------------------
// Link wheel (YouTube downloads)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LinkAction {
    Mp3,
    Mp4,
    Mp4Small,
}

const LINK_ACTIONS: [LinkAction; 3] = [LinkAction::Mp3, LinkAction::Mp4, LinkAction::Mp4Small];
static DOWNLOAD_SEQ: AtomicU32 = AtomicU32::new(0);

impl LinkAction {
    fn label(self) -> &'static str {
        match self {
            Self::Mp3 => "MP3",
            Self::Mp4 => "MP4",
            Self::Mp4Small => "MP4 720p",
        }
    }

    /// yt-dlp format/quality switches for the chosen download.
    fn ytdlp_args(self) -> &'static [&'static str] {
        match self {
            Self::Mp3 => &[
                "--extract-audio",
                "--audio-format",
                "mp3",
                "--audio-quality",
                "0",
            ],
            Self::Mp4 => &[
                "--format",
                "bv*[height<=1080]+ba/b[height<=1080]/b",
                "--merge-output-format",
                "mp4",
                "--remux-video",
                "mp4",
            ],
            Self::Mp4Small => &[
                "--format",
                "bv*[height<=720]+ba/b[height<=720]/b",
                "--merge-output-format",
                "mp4",
                "--remux-video",
                "mp4",
            ],
        }
    }
}

struct LinkWheelApp {
    url: String,
    hovered: Option<usize>,
    status: WheelStatus,
    job: Option<Receiver<std::result::Result<PathBuf, String>>>,
    progress: Option<Arc<AtomicU32>>,
    started_at: Option<Instant>,
    done_at: Option<Instant>,
    placed: bool,
    focused_once: bool,
    /// Set when a file is dropped onto the wheel: switches to the file wheel.
    file_app: Option<WheelApp>,
}

impl LinkWheelApp {
    fn new() -> Self {
        // A copied link is the common case: pre-fill it so the wheel is ready
        // to download as soon as it opens.
        let url = clipboard_text()
            .and_then(|text| normalize_youtube_url(&text))
            .unwrap_or_default();
        Self {
            url,
            hovered: None,
            status: WheelStatus::Idle,
            job: None,
            progress: None,
            started_at: None,
            done_at: None,
            placed: false,
            focused_once: false,
            file_app: None,
        }
    }

    fn idle_or_error(&self) -> bool {
        matches!(self.status, WheelStatus::Idle | WheelStatus::Error(_))
    }

    fn drop_hover_active(&self, ctx: &egui::Context) -> bool {
        self.idle_or_error() && ctx.input(|input| !input.raw.hovered_files.is_empty())
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        if !self.idle_or_error() {
            return;
        }
        let dropped: Vec<PathBuf> = ctx.input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                .filter_map(|file| file.path.clone())
                .collect()
        });
        if dropped.is_empty() {
            return;
        }
        match first_convertible_file(&dropped) {
            Some((path, kind)) => self.show_file(path, kind),
            None => {
                self.status = WheelStatus::Error("Unsupported file type.".into());
            }
        }
    }

    fn show_file(&mut self, path: PathBuf, kind: Kind) {
        let mut app = WheelApp::new(path, kind);
        // The window is already floating under the cursor.
        app.placed = true;
        self.file_app = Some(app);
    }

    fn start_download(&mut self, ctx: &egui::Context, action: LinkAction) {
        if matches!(self.status, WheelStatus::Running(_)) {
            return;
        }
        let Some(url) = normalize_youtube_url(&self.url) else {
            self.status = WheelStatus::Error("Paste a YouTube link first.".into());
            return;
        };
        if Command::new("yt-dlp")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| !status.success())
            .unwrap_or(true)
        {
            self.status = WheelStatus::Error(
                "yt-dlp is not installed. Install it with your package manager.".into(),
            );
            return;
        }

        let dir = download_dir();
        if let Err(err) = std::fs::create_dir_all(&dir) {
            self.status = WheelStatus::Error(format!(
                "Cannot create {}: {err}",
                shorten(&dir.to_string_lossy(), 32)
            ));
            return;
        }

        let sequence = DOWNLOAD_SEQ.fetch_add(1, Ordering::Relaxed);
        let print_file = std::env::temp_dir().join(format!(
            "hyprland-converter-download-{}-{sequence}.path",
            std::process::id()
        ));
        let (tx, rx) = mpsc::channel();
        self.job = Some(rx);
        self.status = WheelStatus::Running(action.label());
        self.done_at = None;
        self.started_at = Some(Instant::now());

        let progress = Arc::new(AtomicU32::new(0));
        self.progress = Some(progress.clone());
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            let result = download_video(action, &url, &dir, &print_file, &progress);
            progress.store(1000, Ordering::Relaxed);
            let _ = tx.send(result);
            repaint.request_repaint();
        });
    }

    fn poll_job(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.job.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(path)) => {
                self.status = WheelStatus::Success(file_name(&path));
                self.done_at = Some(Instant::now());
            }
            Ok(Err(message)) => {
                self.status = WheelStatus::Error(message);
            }
            Err(TryRecvError::Empty) => {
                self.job = Some(rx);
                ctx.request_repaint_after(Duration::from_millis(80));
            }
            Err(TryRecvError::Disconnected) => {
                self.status = WheelStatus::Error("Download stopped unexpectedly.".into());
            }
        }
    }

    fn show_input(&mut self, ctx: &egui::Context, center: egui::Pos2) {
        if !self.idle_or_error() || self.drop_hover_active(ctx) {
            return;
        }
        let edit_id = egui::Id::new("link-url");
        let focused = ctx.memory(|memory| memory.has_focus(edit_id));

        // A single rounded surface: the frame paints the field, and the text
        // edit itself is frameless so it cannot draw a second rectangle inside
        // it. The field is centered in the wheel.
        egui::Area::new(egui::Id::new("link-input"))
            .order(egui::Order::Foreground)
            .fixed_pos(center + egui::vec2(-112.0, -19.0))
            .show(ctx, |ui| {
                ui.set_width(224.0);
                ui.visuals_mut().widgets.inactive.fg_stroke.color = TEXT;
                ui.visuals_mut().widgets.hovered.fg_stroke.color = TEXT;
                ui.visuals_mut().widgets.active.fg_stroke.color = TEXT;
                ui.visuals_mut().selection.bg_fill = BORDER;
                ui.visuals_mut().selection.stroke.color = TEXT;
                ui.vertical_centered(|ui| {
                    egui::Frame::none()
                        .fill(BACKING)
                        .rounding(14.0)
                        .stroke(egui::Stroke::new(
                            if focused { 1.5_f32 } else { 1.0_f32 },
                            if focused { TEXT } else { BORDER },
                        ))
                        .show(ui, |ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.url)
                                    .id(edit_id)
                                    .frame(false)
                                    .desired_width(196.0)
                                    .font(egui::FontId::proportional(13.0))
                                    .text_color(TEXT)
                                    .hint_text(
                                        egui::RichText::new("Paste a YouTube link")
                                            .size(12.0)
                                            .color(FAINT),
                                    )
                                    .margin(egui::vec2(14.0, 10.0)),
                            );
                        });
                });
            });

        if !self.focused_once {
            self.focused_once = true;
            ctx.memory_mut(|memory| memory.request_focus(edit_id));
            ctx.request_repaint();
        }
    }

    fn paint(&mut self, ctx: &egui::Context) {
        let rect = ctx.screen_rect();
        let center = rect.center();
        let painter = ctx.layer_painter(egui::LayerId::background());

        paint_backing(&painter, center);

        if self.drop_hover_active(ctx) {
            painter.circle_filled(center, CENTER_RADIUS, CARD);
            painter.circle_stroke(center, CENTER_RADIUS, egui::Stroke::new(2.0_f32, ACCENT));
            let name = ctx.input(|input| {
                input
                    .raw
                    .hovered_files
                    .iter()
                    .find_map(|file| file.path.as_ref().map(|path| file_name(path)))
            });
            painter.text(
                center + egui::vec2(0.0, -14.0),
                egui::Align2::CENTER_CENTER,
                "Drop to convert",
                egui::FontId::proportional(15.0),
                TEXT,
            );
            painter.text(
                center + egui::vec2(0.0, 14.0),
                egui::Align2::CENTER_CENTER,
                name.map(|name| shorten(&name, 26))
                    .unwrap_or_else(|| "image · audio · video · 3D".into()),
                egui::FontId::proportional(10.5),
                MUTED,
            );
            return;
        }

        let count = LINK_ACTIONS.len();
        let pointer = ctx.input(|input| input.pointer.hover_pos());
        let clicked = ctx.input(|input| input.pointer.primary_clicked());
        let interactive = matches!(self.status, WheelStatus::Idle | WheelStatus::Error(_));
        self.hovered = if interactive {
            pointer.and_then(|pos| segment_at(pos, center, count))
        } else {
            None
        };

        let gap = SEGMENT_GAP / (INNER_RADIUS + OUTER_RADIUS);
        for (index, action) in LINK_ACTIONS.iter().enumerate() {
            let (start, end) = segment_angles(index, count, gap);
            let hovered = self.hovered == Some(index);
            paint_rounded_sector(
                &painter,
                center,
                start,
                end,
                if hovered { SEGMENT_HOVER } else { SEGMENT },
            );

            let mid = (start + end) * 0.5;
            let label_pos =
                center + egui::vec2(mid.cos(), mid.sin()) * ((INNER_RADIUS + OUTER_RADIUS) * 0.5);
            painter.text(
                label_pos,
                egui::Align2::CENTER_CENTER,
                action.label(),
                egui::FontId::proportional(17.0),
                if hovered { egui::Color32::WHITE } else { LABEL },
            );
        }

        if clicked && let Some(index) = self.hovered {
            self.start_download(ctx, LINK_ACTIONS[index]);
        }

        painter.circle_filled(center, CENTER_RADIUS, CARD);
        painter.circle_stroke(center, CENTER_RADIUS, egui::Stroke::new(1.0_f32, BORDER));

        match &self.status {
            WheelStatus::Running(label) => {
                painter.text(
                    center + egui::vec2(0.0, -22.0),
                    egui::Align2::CENTER_CENTER,
                    format!("Downloading {label}…"),
                    egui::FontId::proportional(13.0),
                    ACCENT,
                );
                let fraction = self
                    .progress
                    .as_ref()
                    .map(|progress| progress.load(Ordering::Relaxed) as f32 / 1000.0)
                    .unwrap_or(0.0);
                let bar = egui::Rect::from_center_size(
                    center + egui::vec2(0.0, 10.0),
                    egui::vec2(184.0, 8.0),
                );
                let radius = egui::Rounding::same(4.0);
                painter.rect_filled(bar, radius, BORDER);
                if fraction > 0.0005 {
                    let fill = egui::Rect::from_min_size(
                        bar.min,
                        egui::vec2(bar.width() * fraction.max(0.02), bar.height()),
                    );
                    painter.rect_filled(fill, radius, ACCENT);
                    painter.text(
                        center + egui::vec2(0.0, 32.0),
                        egui::Align2::CENTER_CENTER,
                        format!("{:>3.0}%", fraction * 100.0),
                        egui::FontId::proportional(10.5),
                        FAINT,
                    );
                } else {
                    let elapsed = self
                        .started_at
                        .map(|started| started.elapsed().as_secs_f32())
                        .unwrap_or(0.0);
                    let segment = bar.width() * 0.30;
                    let phase = (elapsed * 0.9).rem_euclid(2.0);
                    let travel = if phase <= 1.0 { phase } else { 2.0 - phase };
                    let x = bar.left() + (bar.width() - segment) * travel;
                    painter.rect_filled(
                        egui::Rect::from_min_size(
                            egui::pos2(x, bar.top()),
                            egui::vec2(segment, bar.height()),
                        ),
                        radius,
                        ACCENT,
                    );
                    painter.text(
                        center + egui::vec2(0.0, 32.0),
                        egui::Align2::CENTER_CENTER,
                        "contacting YouTube…",
                        egui::FontId::proportional(10.5),
                        FAINT,
                    );
                }
                ctx.request_repaint_after(Duration::from_millis(50));
            }
            WheelStatus::Success(saved) => {
                painter.text(
                    center + egui::vec2(0.0, -10.0),
                    egui::Align2::CENTER_CENTER,
                    "Saved",
                    egui::FontId::proportional(15.0),
                    SUCCESS,
                );
                let bar = egui::Rect::from_center_size(
                    center + egui::vec2(0.0, 18.0),
                    egui::vec2(184.0, 8.0),
                );
                painter.rect_filled(bar, egui::Rounding::same(4.0), SUCCESS);
                painter.text(
                    center + egui::vec2(0.0, 40.0),
                    egui::Align2::CENTER_CENTER,
                    shorten(saved, 26),
                    egui::FontId::proportional(11.0),
                    MUTED,
                );
            }
            WheelStatus::Idle => {
                painter.text(
                    center + egui::vec2(0.0, 38.0),
                    egui::Align2::CENTER_CENTER,
                    "or drop a file here",
                    egui::FontId::proportional(10.5),
                    FAINT,
                );
            }
            WheelStatus::Error(message) => {
                painter.text(
                    center + egui::vec2(0.0, 24.0),
                    egui::Align2::CENTER_CENTER,
                    shorten(message, 38),
                    egui::FontId::proportional(10.0),
                    ERROR,
                );
            }
        }
    }
}

impl eframe::App for LinkWheelApp {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.handle_dropped_files(ctx);
        if let Some(file_app) = self.file_app.as_mut() {
            file_app.update(ctx, frame);
            return;
        }

        self.poll_job(ctx);

        if !self.placed {
            self.placed = true;
            place_wheel_window();
        }

        if ctx.input(|input| input.key_pressed(egui::Key::Escape))
            && !matches!(self.status, WheelStatus::Running(_))
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(egui::Color32::TRANSPARENT))
            .show(ctx, |ui| {
                ui.painter()
                    .rect_filled(ui.max_rect(), 0.0, egui::Color32::TRANSPARENT);
            });
        self.paint(ctx);
        self.show_input(ctx, ctx.screen_rect().center());

        if let Some(done) = self.done_at
            && done.elapsed() > Duration::from_millis(1800)
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }
}

/// Runs yt-dlp and reports progress through `progress`. Returns the saved file
/// (or the download folder when yt-dlp did not print a path).
fn download_video(
    action: LinkAction,
    url: &str,
    dir: &Path,
    print_file: &Path,
    progress: &AtomicU32,
) -> std::result::Result<PathBuf, String> {
    let output_template = dir.join("%(title).120B [%(id)s].%(ext)s");
    let mut child = Command::new("yt-dlp")
        .args(["--newline", "--no-playlist", "--no-simulate", "--progress"])
        .args(["--progress-template", "download:%(progress._percent_str)s"])
        .arg("--print-to-file")
        .arg("after_move:filepath")
        .arg(print_file)
        .arg("-o")
        .arg(&output_template)
        .args(action.ytdlp_args())
        .arg("--")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("Cannot start yt-dlp: {err}"))?;

    let stderr = child.stderr.take();
    let stderr_reader = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut stderr) = stderr {
            let _ = stderr.read_to_string(&mut text);
        }
        text
    });

    if let Some(stdout) = child.stdout.take() {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if let Some(fraction) = parse_download_progress(&line) {
                        // yt-dlp downloads video and audio separately and resets
                        // its percentage between them. Keep the bar monotonic,
                        // capped below 100% until post-processing really finishes.
                        let value = (fraction.clamp(0.0, 1.0) * 995.0).round() as u32;
                        if value > progress.load(Ordering::Relaxed) {
                            progress.store(value, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
    }

    let status = child.wait();
    let stderr = stderr_reader.join().unwrap_or_default();
    let saved = std::fs::read_to_string(print_file).ok().and_then(|text| {
        text.lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(PathBuf::from)
    });
    let _ = std::fs::remove_file(print_file);

    if status.map(|status| status.success()).unwrap_or(false) {
        Ok(saved.unwrap_or_else(|| dir.to_path_buf()))
    } else {
        Err(download_error(&stderr))
    }
}

/// Accepts the common YouTube URL shapes and returns a canonical watch URL.
/// Keeping only the video id also strips playlist/tracking parameters.
fn normalize_youtube_url(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return None;
    }
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let lower = rest.to_ascii_lowercase();
    let host_end = lower.find(['/', '?', '#']).unwrap_or(lower.len());
    let host = lower[..host_end]
        .strip_prefix("www.")
        .unwrap_or(&lower[..host_end]);
    if !matches!(
        host,
        "youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtu.be" | "youtube-nocookie.com"
    ) {
        return None;
    }

    let path = &rest[host_end..];
    let lower_path = &lower[host_end..];
    let id = if host == "youtu.be" {
        path.trim_start_matches('/')
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
    } else if let Some(prefix) = ["/shorts/", "/live/", "/embed/", "/v/"]
        .iter()
        .find(|prefix| lower_path.starts_with(**prefix))
    {
        path[prefix.len()..]
            .split(['?', '#', '/'])
            .next()
            .unwrap_or_default()
    } else if lower_path.starts_with("/watch?") {
        let query = &path["/watch?".len()..];
        query
            .split('&')
            .find_map(|pair| {
                let (key, value) = pair.split_once('=')?;
                key.eq_ignore_ascii_case("v").then_some(value)
            })
            .unwrap_or_default()
    } else {
        ""
    };
    let id = id.trim();
    if !(6..=32).contains(&id.len())
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    Some(format!("https://youtu.be/{id}"))
}

fn parse_download_progress(line: &str) -> Option<f32> {
    let percent = line
        .split_whitespace()
        .find(|token| token.ends_with('%'))?
        .trim_end_matches('%');
    percent
        .trim()
        .parse::<f32>()
        .ok()
        .map(|value| (value / 100.0).clamp(0.0, 1.0))
}

fn download_error(stderr: &str) -> String {
    let first_error = stderr.lines().rev().find(|line| line.contains("ERROR:"));
    let line = first_error
        .or_else(|| stderr.lines().rev().find(|line| !line.trim().is_empty()))
        .unwrap_or("yt-dlp failed")
        .trim();
    let line = line.strip_prefix("ERROR:").unwrap_or(line).trim();
    format!("yt-dlp: {}", shorten(line, 90))
}

fn download_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_DOWNLOAD_DIR") {
        let path = PathBuf::from(dir);
        if !path.as_os_str().is_empty() {
            return path;
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join("Downloads");
    }
    PathBuf::from("Downloads")
}

// ---------------------------------------------------------------------------
// Geometry / helpers
// ---------------------------------------------------------------------------

fn wheel_formats(input: &Path, kind: Kind) -> Vec<WheelFormat> {
    let source = extension_of(input);
    let all: &[&str] = match kind {
        Kind::Image => &["png", "jpg", "webp", "bmp", "gif", "tiff"],
        Kind::Audio => &["mp3", "wav", "flac", "ogg", "m4a", "aac"],
        Kind::Video => &["mp4", "webm", "mkv", "gif", "mp3", "wav"],
        Kind::Model => &["glb", "obj", "stl", "ply"],
        Kind::Other => &[],
    };

    all.iter()
        .filter(|ext| {
            // Photos can always target GIF, even when the source already is a
            // GIF: re-encoding flattens an animation to a single frame.
            let same = ext.eq_ignore_ascii_case(&source);
            !same || (kind == Kind::Image && **ext == "gif")
        })
        .map(|ext| WheelFormat { ext })
        .collect()
}

/// Soft shadow and the light card that holds the ring.
fn paint_backing(painter: &egui::Painter, center: egui::Pos2) {
    for (growth, alpha) in [(22.0, 10), (15.0, 16), (8.0, 24)] {
        painter.circle_filled(
            center,
            OUTER_RADIUS + growth,
            egui::Color32::from_rgba_unmultiplied(17, 17, 20, alpha),
        );
    }
    painter.circle_filled(center, OUTER_RADIUS + 6.0, BACKING);
    painter.circle_stroke(
        center,
        OUTER_RADIUS + 6.0,
        egui::Stroke::new(1.0_f32, BORDER),
    );
}

/// One rounded annular sector. Drawn as a triangle mesh instead of
/// `Shape::convex_polygon`: an annular sector is concave along its inner arc,
/// which made the old polygon fill and stroke spill a stray line into each
/// segment. The mesh also gets a one-pixel transparent rim, because a raw mesh
/// has hard edges and looks jagged on the rounded corners.
fn paint_rounded_sector(
    painter: &egui::Painter,
    center: egui::Pos2,
    start: f32,
    end: f32,
    fill: egui::Color32,
) {
    let outline = rounded_sector_outline(
        center,
        INNER_RADIUS,
        OUTER_RADIUS,
        start,
        end,
        SEGMENT_RADIUS,
    );
    let triangles = triangulate(&outline);
    let normals = outline_normals(&outline);
    let feathering = 1.0_f32;

    let mut mesh = egui::Mesh::default();
    // Opaque interior vertices, then an outer ring of transparent vertices.
    for point in &outline {
        mesh.colored_vertex(*point, fill);
    }
    for (point, normal) in outline.iter().zip(&normals) {
        mesh.colored_vertex(*point + *normal * feathering, egui::Color32::TRANSPARENT);
    }

    let edge = outline.len() as u32;
    for [a, b, c] in triangles {
        mesh.add_triangle(a, b, c);
    }
    for index in 0..edge {
        let next = (index + 1) % edge;
        mesh.add_triangle(index, next, edge + index);
        mesh.add_triangle(next, edge + next, edge + index);
    }
    painter.add(egui::Shape::mesh(mesh));
}

/// Outward unit normals for a simple polygon boundary.
fn outline_normals(points: &[egui::Pos2]) -> Vec<egui::Vec2> {
    let count = points.len();
    let mut area = 0.0_f32;
    for index in 0..count {
        let a = points[index];
        let b = points[(index + 1) % count];
        area += a.x * b.y - b.x * a.y;
    }
    let orientation = if area >= 0.0 { 1.0 } else { -1.0 };
    (0..count)
        .map(|index| {
            let prev = points[(index + count - 1) % count];
            let next = points[(index + 1) % count];
            let tangent = (next - prev).normalized();
            egui::vec2(tangent.y, -tangent.x) * orientation
        })
        .collect()
}

fn rounded_sector_outline(
    center: egui::Pos2,
    inner: f32,
    outer: f32,
    start: f32,
    end: f32,
    radius: f32,
) -> Vec<egui::Pos2> {
    let steps = 10;
    // Sample the arcs finely enough that the curves stay smooth on a 1x
    // display, where a coarse ring would show flat facets.
    let arc_steps = (((end - start).abs() / 0.035).ceil() as usize).clamp(12, 96);
    // Leave a small gap between neighbours; the rounded corners provide most
    // of the visual separation.
    let r = radius.min((outer - inner) * 0.45);
    let er = |angle: f32| egui::vec2(angle.cos(), angle.sin());
    let et = |angle: f32| egui::vec2(-angle.sin(), angle.cos());
    let point = |angle: f32, dist: f32| center + er(angle) * dist;

    let mut points = Vec::new();
    // Outer-start corner: radial edge going out, then along the outer arc.
    push_corner(
        &mut points,
        point(start, outer),
        er(start),
        et(start),
        r,
        steps,
    );
    let a0 = start + r / outer;
    let a1 = end - r / outer;
    for step in 1..arc_steps {
        let angle = a0 + (a1 - a0) * step as f32 / arc_steps as f32;
        points.push(point(angle, outer));
    }
    // Outer-end corner.
    push_corner(&mut points, point(end, outer), et(end), -er(end), r, steps);
    // Inner-end corner: radial edge going in, then back along the inner arc.
    push_corner(&mut points, point(end, inner), -er(end), -et(end), r, steps);
    let b0 = end - r / inner;
    let b1 = start + r / inner;
    for step in 1..arc_steps {
        let angle = b0 + (b1 - b0) * step as f32 / arc_steps as f32;
        points.push(point(angle, inner));
    }
    // Inner-start corner.
    push_corner(
        &mut points,
        point(start, inner),
        -et(start),
        er(start),
        r,
        steps,
    );
    points
}

fn push_corner(
    points: &mut Vec<egui::Pos2>,
    corner: egui::Pos2,
    t_in: egui::Vec2,
    t_out: egui::Vec2,
    r: f32,
    steps: usize,
) {
    // For a right-angle corner the arc center sits r in both tangent
    // directions from the sharp corner.
    let arc_center = corner + (t_out - t_in) * r;
    let start = -t_out;
    let end = t_in;
    let a0 = start.y.atan2(start.x);
    let a1 = end.y.atan2(end.x);
    let mut delta = a1 - a0;
    while delta > std::f32::consts::PI {
        delta -= std::f32::consts::TAU;
    }
    while delta < -std::f32::consts::PI {
        delta += std::f32::consts::TAU;
    }
    for step in 0..=steps {
        let angle = a0 + delta * step as f32 / steps as f32;
        points.push(arc_center + egui::vec2(angle.cos(), angle.sin()) * r);
    }
}

/// Ear-clipping triangulation for a simple (possibly concave) polygon.
fn triangulate(points: &[egui::Pos2]) -> Vec<[u32; 3]> {
    let n = points.len();
    if n < 3 {
        return Vec::new();
    }
    let mut area = 0.0_f32;
    for index in 0..n {
        let a = points[index];
        let b = points[(index + 1) % n];
        area += a.x * b.y - b.x * a.y;
    }
    let clockwise = area < 0.0;
    let mut remaining: Vec<usize> = (0..n).collect();
    let mut triangles = Vec::with_capacity(n - 2);
    while remaining.len() > 3 {
        let count = remaining.len();
        let mut clipped = false;
        for index in 0..count {
            let prev = remaining[(index + count - 1) % count];
            let curr = remaining[index];
            let next = remaining[(index + 1) % count];
            let a = points[prev];
            let b = points[curr];
            let c = points[next];
            let cross = (b.x - a.x) * (c.y - b.y) - (b.y - a.y) * (c.x - b.x);
            let convex = if clockwise { cross < 0.0 } else { cross > 0.0 };
            if !convex {
                continue;
            }
            let blocked = remaining.iter().any(|&other| {
                other != prev
                    && other != curr
                    && other != next
                    && point_in_triangle(points[other], a, b, c)
            });
            if blocked {
                continue;
            }
            triangles.push([prev as u32, curr as u32, next as u32]);
            remaining.remove(index);
            clipped = true;
            break;
        }
        if !clipped {
            break;
        }
    }
    if remaining.len() == 3 {
        triangles.push([
            remaining[0] as u32,
            remaining[1] as u32,
            remaining[2] as u32,
        ]);
    }
    triangles
}

fn point_in_triangle(p: egui::Pos2, a: egui::Pos2, b: egui::Pos2, c: egui::Pos2) -> bool {
    let d1 = (p.x - b.x) * (a.y - b.y) - (a.x - b.x) * (p.y - b.y);
    let d2 = (p.x - c.x) * (b.y - c.y) - (b.x - c.x) * (p.y - c.y);
    let d3 = (p.x - a.x) * (c.y - a.y) - (c.x - a.x) * (p.y - a.y);
    // Points on an edge do not block an ear; with finely sampled arcs many
    // boundary points are nearly collinear, and treating them as inside would
    // leave holes in the mesh.
    const EPSILON: f32 = 1e-4;
    (d1 > EPSILON && d2 > EPSILON && d3 > EPSILON)
        || (d1 < -EPSILON && d2 < -EPSILON && d3 < -EPSILON)
}

/// GIF length matters only when clipping a video; image→GIF is a still image.
fn needs_gif_length(kind: Kind, ext: &str) -> bool {
    kind == Kind::Video && ext.eq_ignore_ascii_case("gif")
}

/// Positions the six GIF-length pills in two rows inside the center disc.
fn gif_choice_rects(center: egui::Pos2) -> [(u32, egui::Rect); GIF_LENGTHS.len()] {
    const COLUMNS: usize = 3;
    const WIDTH: f32 = 58.0;
    const HEIGHT: f32 = 24.0;
    const GAP_X: f32 = 7.0;
    const GAP_Y: f32 = 6.0;
    let total_width = COLUMNS as f32 * WIDTH + (COLUMNS as f32 - 1.0) * GAP_X;
    let start_x = center.x - total_width / 2.0;
    let start_y = center.y + 22.0;
    std::array::from_fn(|index| {
        let column = index % COLUMNS;
        let row = index / COLUMNS;
        let min = egui::pos2(
            start_x + column as f32 * (WIDTH + GAP_X),
            start_y + row as f32 * (HEIGHT + GAP_Y),
        );
        (
            GIF_LENGTHS[index],
            egui::Rect::from_min_size(min, egui::vec2(WIDTH, HEIGHT)),
        )
    })
}

fn gif_length_at(pointer: egui::Pos2, center: egui::Pos2) -> Option<u32> {
    gif_choice_rects(center)
        .into_iter()
        .find(|(_, pill)| pill.contains(pointer))
        .map(|(seconds, _)| seconds)
}

/// Angular bounds of a ring segment, with the first segment centered at the
/// top of the wheel and `gap` radians left open on either side.
fn segment_angles(index: usize, count: usize, gap: f32) -> (f32, f32) {
    let span = std::f32::consts::TAU / count as f32;
    let base = -std::f32::consts::FRAC_PI_2 - span * 0.5 + index as f32 * span;
    (base + gap, base + span - gap)
}

fn segment_at(pointer: egui::Pos2, center: egui::Pos2, count: usize) -> Option<usize> {
    if count == 0 {
        return None;
    }
    let offset = pointer - center;
    let radius = offset.length();
    if radius < INNER_RADIUS || radius > OUTER_RADIUS {
        return None;
    }
    let mut angle = offset.y.atan2(offset.x) + std::f32::consts::FRAC_PI_2;
    if angle < 0.0 {
        angle += std::f32::consts::TAU;
    }
    let span = std::f32::consts::TAU / count as f32;
    Some((((angle + span * 0.5) / span).floor() as usize) % count)
}

fn unique_output(input: &Path, ext: &str) -> PathBuf {
    let dir = input
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = input
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".into());
    let same = extension_of(input).eq_ignore_ascii_case(ext);

    let mut candidate = dir.join(format!("{stem}.{ext}"));
    if !same && !candidate.exists() {
        return candidate;
    }
    candidate = dir.join(format!("{stem}_converted.{ext}"));
    let mut counter = 1;
    while candidate.exists() {
        candidate = dir.join(format!("{stem}_converted-{counter}.{ext}"));
        counter += 1;
    }
    candidate
}

fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

fn shorten(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars || max_chars < 5 {
        return text.to_string();
    }
    let keep = max_chars / 2 - 1;
    let head: String = chars[..keep].iter().collect();
    let tail: String = chars[chars.len() - keep..].iter().collect();
    format!("{head}…{tail}")
}

fn wheel_position() -> Option<[f32; 2]> {
    let cursor = cursor_position()?;
    let half = WHEEL_SIZE / 2.0;
    let (mut x, mut y) = (cursor.0 - half, cursor.1 - half);

    if let Some((mx, my, mw, mh)) = monitor_at(cursor.0, cursor.1) {
        x = x.clamp(mx, (mx + mw - WHEEL_SIZE).max(mx));
        y = y.clamp(my, (my + mh - WHEEL_SIZE).max(my));
    }
    Some([x, y])
}

/// Hyprland tiles new windows and ignores the initial position. Called on the
/// first frame (the window is mapped by then), this asks the compositor to keep
/// the wheel floating and move it under the mouse cursor. No-op elsewhere.
fn place_wheel_window() {
    std::thread::spawn(|| {
        let Some([x, y]) = wheel_position() else {
            return;
        };
        let move_command = format!(
            "hl.dsp.window.move({{ window = \"class:hyprland-converter-wheel\", x = {x:.0}, y = {y:.0}, relative = false }})"
        );
        for _ in 0..25 {
            let floated = Command::new("hyprctl")
                .args([
                    "dispatch",
                    "hl.dsp.window.float({ window = \"class:hyprland-converter-wheel\", action = \"enable\" })",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
            let moved = Command::new("hyprctl")
                .args(["dispatch", &move_command])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
            if floated && moved && wheel_at(x, y) {
                return;
            }
            std::thread::sleep(Duration::from_millis(60));
        }
    });
}

/// True when the wheel client exists and sits at the requested screen position.
fn wheel_at(x: f32, y: f32) -> bool {
    let Ok(output) = Command::new("hyprctl")
        .args(["clients", "-j"])
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return false;
    };
    let Some(clients) = value.as_array() else {
        return false;
    };
    clients.iter().any(|client| {
        let class_matches = client["class"].as_str() == Some("hyprland-converter-wheel");
        let close = |value: Option<&serde_json::Value>, target: f32| {
            value
                .and_then(|value| value.as_f64())
                .map(|value| (value - target as f64).abs() <= 2.0)
                .unwrap_or(false)
        };
        class_matches && close(client["at"].get(0), x) && close(client["at"].get(1), y)
    })
}

fn cursor_position() -> Option<(f32, f32)> {
    let output = Command::new("hyprctl")
        .arg("cursorpos")
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let (x, y) = text.trim().split_once(',')?;
    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
}

fn monitor_at(x: f32, y: f32) -> Option<(f32, f32, f32, f32)> {
    let output = Command::new("hyprctl")
        .args(["monitors", "-j"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let monitors: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let monitors = monitors.as_array()?;
    let mut fallback = None;
    for monitor in monitors {
        let mx = monitor["x"].as_f64()? as f32;
        let my = monitor["y"].as_f64()? as f32;
        let mw = monitor["width"].as_f64()? as f32;
        let mh = monitor["height"].as_f64()? as f32;
        fallback.get_or_insert((mx, my, mw, mh));
        if x >= mx && x < mx + mw && y >= my && y < my + mh {
            return Some((mx, my, mw, mh));
        }
    }
    fallback
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hyprland-converter-wheel-test-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_uri_list_and_skips_unsupported_files() {
        let dir = temp_dir("uri");
        let file = dir.join("my picture.png");
        fs::write(&file, b"x").unwrap();
        let text = format!("# comment\r\nfile://{}\r\n", file.display());
        assert_eq!(parse_file_list(&text).unwrap(), file);

        let text = format!(
            "file://{}/missing.png\nfile://{}/notes.txt\n",
            dir.display(),
            dir.display()
        );
        assert!(parse_file_list(&text).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_gnome_copied_files_and_plain_paths() {
        let dir = temp_dir("gnome");
        let file = dir.join("photo.png");
        fs::write(&file, b"x").unwrap();
        let text = format!("copy\nfile://{}", file.display());
        assert_eq!(parse_file_list(&text).unwrap(), file);
        assert_eq!(parse_file_list(&file.to_string_lossy()).unwrap(), file);
        assert!(parse_file_list("photo.png").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn percent_decodes_file_uris() {
        assert_eq!(percent_decode("a%20b%2Fc"), "a b/c");
        assert_eq!(percent_decode("plain"), "plain");
    }

    #[test]
    fn title_matches_the_selected_folder() {
        assert!(title_matches_folder(
            "wheel-test2 - Thunar",
            Path::new("/tmp/wheel-test2/photo.png")
        ));
        assert!(title_matches_folder(
            "/tmp/wheel-test2 - Thunar",
            Path::new("/tmp/wheel-test2/photo.png")
        ));
        assert!(!title_matches_folder(
            "other - Thunar",
            Path::new("/tmp/wheel-test2/photo.png")
        ));
    }

    #[test]
    fn gif_length_is_offered_only_for_video_to_gif() {
        assert!(needs_gif_length(Kind::Video, "gif"));
        assert!(needs_gif_length(Kind::Video, "GIF"));
        assert!(!needs_gif_length(Kind::Image, "gif"));
        assert!(!needs_gif_length(Kind::Video, "mp4"));
    }

    #[test]
    fn gif_length_pills_fit_inside_the_center_disc() {
        let center = egui::pos2(280.0, 280.0);
        let choices = gif_choice_rects(center);
        assert_eq!(
            choices
                .iter()
                .map(|(seconds, _)| *seconds)
                .collect::<Vec<_>>(),
            vec![3, 5, 10, 15, 30, 60]
        );
        for (_, pill) in choices {
            for corner in [
                pill.left_top(),
                pill.right_top(),
                pill.left_bottom(),
                pill.right_bottom(),
            ] {
                assert!(corner.distance(center) < CENTER_RADIUS);
            }
        }
    }

    #[test]
    fn segment_hit_testing_matches_the_painted_ring() {
        let center = egui::pos2(280.0, 280.0);
        for count in [3, 5, 6] {
            for index in 0..count {
                let (start, end) = segment_angles(index, count, 0.0);
                let mid = (start + end) * 0.5;
                let point = center
                    + egui::vec2(mid.cos(), mid.sin()) * ((INNER_RADIUS + OUTER_RADIUS) * 0.5);
                assert_eq!(segment_at(point, center, count), Some(index));
            }
        }
    }

    #[test]
    fn gif_length_hit_testing_matches_pills() {
        let center = egui::pos2(280.0, 280.0);
        for (seconds, pill) in gif_choice_rects(center) {
            assert_eq!(gif_length_at(pill.center(), center), Some(seconds));
        }
        assert_eq!(gif_length_at(center, center), None);
    }

    #[test]
    fn wheel_gif_conversion_uses_the_chosen_length() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let dir = temp_dir("wheel-gif");
        let input = dir.join("clip.mp4");
        let created = Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=2:size=160x120:rate=10",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&input)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !created {
            let _ = fs::remove_dir_all(&dir);
            return;
        }

        let mut app = WheelApp::new(input, Kind::Video);
        let index = app
            .formats
            .iter()
            .position(|format| format.ext == "gif")
            .unwrap();
        app.options.gif_seconds = 1;
        let ctx = egui::Context::default();
        app.start_conversion(&ctx, index);

        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            app.poll_job(&ctx);
            if matches!(app.status, WheelStatus::Success(_) | WheelStatus::Error(_)) {
                break;
            }
            assert!(Instant::now() < deadline, "wheel conversion timed out");
            std::thread::sleep(Duration::from_millis(20));
        }
        match &app.status {
            WheelStatus::Success(_) => {}
            WheelStatus::Error(message) => panic!("wheel conversion failed: {message}"),
            _ => unreachable!(),
        }
        assert_eq!(app.progress.as_ref().unwrap().load(Ordering::Relaxed), 1000);
        assert!(dir.join("clip.gif").is_file());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wheel_formats_skip_the_source_extension() {
        let formats = wheel_formats(Path::new("picture.png"), Kind::Image);
        let extensions: Vec<&str> = formats.iter().map(|format| format.ext).collect();
        assert!(!extensions.contains(&"png"));
        assert!(extensions.contains(&"jpg"));
        assert!(extensions.contains(&"webp"));

        let video = wheel_formats(Path::new("clip.mp4"), Kind::Video);
        let extensions: Vec<&str> = video.iter().map(|format| format.ext).collect();
        assert!(extensions.contains(&"gif"));
        assert!(extensions.contains(&"mp3"));

        // A GIF photo can still target GIF: that flattens it to one frame.
        let gif = wheel_formats(Path::new("animated.gif"), Kind::Image);
        assert!(gif.iter().any(|format| format.ext == "gif"));
        // Other source formats are still skipped.
        let photo = wheel_formats(Path::new("photo.png"), Kind::Image);
        assert!(!photo.iter().any(|format| format.ext == "png"));
    }

    #[test]
    fn unique_output_avoids_existing_files() {
        let dir = temp_dir("unique");
        let input = dir.join("photo.png");
        fs::write(&input, b"x").unwrap();

        assert_eq!(unique_output(&input, "jpg"), dir.join("photo.jpg"));

        fs::write(dir.join("photo.jpg"), b"x").unwrap();
        assert_eq!(
            unique_output(&input, "jpg"),
            dir.join("photo_converted.jpg")
        );

        fs::write(dir.join("photo_converted.jpg"), b"x").unwrap();
        assert_eq!(
            unique_output(&input, "jpg"),
            dir.join("photo_converted-1.jpg")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalizes_youtube_links_to_a_watch_url() {
        let canonical = "https://youtu.be/dQw4w9WgXcQ";
        for input in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "youtube.com/watch?v=dQw4w9WgXcQ&t=42s",
            "https://m.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ?t=1",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/live/dQw4w9WgXcQ",
            "  YouTube.com/watch?v=dQw4w9WgXcQ  ",
        ] {
            assert_eq!(
                normalize_youtube_url(input).as_deref(),
                Some(canonical),
                "{input}"
            );
        }
    }

    #[test]
    fn rejects_non_youtube_links() {
        for input in [
            "",
            "not a link",
            "https://example.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com.evil.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/playlist?list=PL123",
            "https://youtu.be/",
        ] {
            assert_eq!(normalize_youtube_url(input), None, "{input}");
        }
    }

    #[test]
    fn parses_ytdlp_progress_lines() {
        assert_eq!(parse_download_progress(" 12.3%"), Some(0.123));
        assert_eq!(
            parse_download_progress("download:  100.0% of 12.34MiB"),
            Some(1.0)
        );
        assert_eq!(
            parse_download_progress("[download] Destination: clip.mp4"),
            None
        );
        assert_eq!(parse_download_progress("download: N/A"), None);
    }

    #[test]
    fn link_actions_offer_audio_and_video_downloads() {
        assert_eq!(
            LINK_ACTIONS.map(LinkAction::label),
            ["MP3", "MP4", "MP4 720p"]
        );
        assert!(LinkAction::Mp3.ytdlp_args().contains(&"--extract-audio"));
        assert!(
            LinkAction::Mp4
                .ytdlp_args()
                .contains(&"--merge-output-format")
        );
        assert!(
            LinkAction::Mp4Small
                .ytdlp_args()
                .iter()
                .any(|arg| arg.contains("height<=720"))
        );
    }

    #[test]
    fn dropped_files_choose_the_first_supported_file() {
        let dir = temp_dir("drops");
        let photo = dir.join("photo.png");
        let notes = dir.join("notes.txt");
        let missing = dir.join("missing.mp4");
        fs::write(&photo, b"x").unwrap();
        fs::write(&notes, b"x").unwrap();

        let found = first_convertible_file(&[notes.clone(), missing, photo.clone()]).unwrap();
        assert_eq!(found.0, photo);
        assert_eq!(found.1, Kind::Image);
        assert!(first_convertible_file(&[notes]).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropping_a_file_switches_to_the_file_wheel() {
        let dir = temp_dir("drop-switch");
        let photo = dir.join("photo.png");
        fs::write(&photo, b"x").unwrap();

        let mut app = LinkWheelApp::new();
        app.show_file(photo.clone(), Kind::Image);
        let file_app = app.file_app.as_ref().unwrap();
        assert_eq!(file_app.input, photo);
        assert!(file_app.placed);
        assert!(file_app.formats.iter().any(|format| format.ext == "jpg"));

        let _ = fs::remove_dir_all(&dir);
    }

    /// Manual end-to-end check of the exact yt-dlp invocation used by the
    /// wheel. Ignored by default because it needs network access.
    #[test]
    #[ignore = "downloads a real YouTube video; run manually"]
    fn downloads_a_youtube_video_with_ytdlp() {
        if Command::new("yt-dlp").arg("--version").output().is_err() {
            return;
        }
        let dir = temp_dir("ytdlp");
        let progress = AtomicU32::new(0);
        let print_file = dir.join("saved.path");
        let saved = download_video(
            LinkAction::Mp4Small,
            "https://youtu.be/jNQXAC9IVRw",
            &dir,
            &print_file,
            &progress,
        )
        .unwrap();
        assert!(saved.is_file(), "{} should exist", saved.display());
        assert!(progress.load(Ordering::Relaxed) > 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
