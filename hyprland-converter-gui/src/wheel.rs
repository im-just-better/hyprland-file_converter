//! The two wheel windows.
//!
//! The format wheel converts one file: its target formats form a ring around
//! the mouse cursor, and clicking one converts with the default options. The
//! link wheel downloads a YouTube link instead, or becomes a format wheel when
//! a file is dropped onto it. Both close once the file is saved.

use crate::convert::{
    ConvertOptions, Kind, convert_file, extension_of, file_name, human_size, reserve_output,
    upscale_file, upscale_limit, upscale_probe, upscaled_extension,
};
use crate::job::{self, Job};
use crate::notify::Notifier;
use crate::outside::Reaction;
use crate::ring::*;
use crate::upscale::Scale;
use crate::window::{self, App};
use crate::youtube::{self, LINK_ACTIONS, LinkAction};
use crate::{capture, daemon, desktop};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

const GIF_LENGTHS: [u32; 6] = [3, 5, 10, 15, 30, 60];

// kezdő picsa (lwk cooked ngl ts pmo)

/// Opens the format wheel for a file, or for a copied one when none is given.
/// Does nothing without a supported file.
pub fn run_wheel(input: Option<PathBuf>) -> anyhow::Result<()> {
    // Asked for by name, not by a gesture: say why nothing opens.
    if input.is_some() && daemon::only_wheel().is_none() {
        crate::report("A wheel is already open", "Close it first, then try again.");
        return Ok(());
    }
    open_window(|| format_wheel(input.or_else(capture::file_from_clipboard)?))
}

/// Opens the link wheel.
pub fn run_links() -> anyhow::Result<()> {
    daemon::keep_warm();
    open_window(|| Some(LinkWheelApp::new()))
}

/// Opens the format wheel for the file selected in the focused file manager.
pub fn run_trigger() -> anyhow::Result<()> {
    daemon::keep_warm();
    open_window(|| format_wheel(capture::selected_file()?))
}

fn format_wheel(input: PathBuf) -> Option<WheelApp> {
    match Kind::from_path(&input) {
        Kind::Other => None,
        kind => Some(WheelApp::new(input, kind)),
    }
}

/// Shows what `prepare` returns. It runs while the window is being set up. Does
/// nothing while another wheel is open.
fn open_window<A: App>(prepare: impl FnOnce() -> Option<A> + Send) -> anyhow::Result<()> {
    // Before anything is copied or connected. Not held while looking for a file,
    // which may take a second and find none.
    if daemon::only_wheel().is_none() {
        return Ok(());
    }
    window::run(
        || {
            let app = prepare()?;
            let only = Some(daemon::only_wheel()?);
            Some((Only { app, only }, desktop::cursor()))
        },
        |cursor| desktop::place_wheel(WHEEL_SIZE, cursor),
    )
}

/// The one wheel that is open. The next may open once the window is gone, also
/// while this one still works in the background.
struct Only<A> {
    app: A,
    only: Option<daemon::OnlyWheel>,
}

impl<A: App> App for Only<A> {
    fn update(&mut self, ctx: &egui::Context) {
        self.app.update(ctx);
    }

    fn reaction(&self, now: Instant) -> Reaction {
        self.app.reaction(now)
    }

    fn on_exit(&mut self) {
        self.only = None;
        self.app.on_exit();
    }
}

fn close(ctx: &egui::Context) {
    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
}

// ---------------------------------------------------------------------------
// Background job
// ---------------------------------------------------------------------------

enum Status {
    Idle,
    Running {
        label: &'static str,
        /// Set for upscaling, which can go on without the window.
        upscale: Option<Scale>,
        started: Instant,
        job: Arc<Job>,
        result: Receiver<Result<PathBuf, String>>,
    },
    Success {
        saved: String,
        done: Instant,
    },
    Error(String),
}

impl Status {
    /// Runs `work` on a thread.
    fn start(
        ctx: &egui::Context,
        label: &'static str,
        work: impl FnOnce(&Job) -> Result<PathBuf, String> + Send + 'static,
    ) -> Self {
        Self::launch(ctx, label, None, work)
    }

    fn launch(
        ctx: &egui::Context,
        label: &'static str,
        upscale: Option<Scale>,
        work: impl FnOnce(&Job) -> Result<PathBuf, String> + Send + 'static,
    ) -> Self {
        let job = Arc::new(Job::default());
        job::cancel_on_termination(&job);
        let (sender, result) = mpsc::channel();
        let (worker_job, repaint) = (job.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = sender.send(work(&worker_job));
            repaint.request_repaint();
        });
        Self::Running {
            label,
            upscale,
            started: Instant::now(),
            job,
            result,
        }
    }

    fn poll(&mut self) {
        let Self::Running { result, .. } = self else {
            return;
        };
        *self = match result.try_recv() {
            Ok(Ok(path)) => Self::Success {
                saved: file_name(&path),
                done: Instant::now(),
            },
            Ok(Err(message)) => Self::Error(message),
            Err(TryRecvError::Disconnected) => Self::Error("Stopped unexpectedly.".into()),
            Err(TryRecvError::Empty) => return,
        };
    }

    /// Stops the job when the window closes. A program ends at once, but image
    /// and model work cannot be interrupted: wait for it (the window is already
    /// hidden), so that its file is complete and then removed, not half-written.
    fn cancel(&self) {
        if let Self::Running { job, result, .. } = self {
            job.cancel();
            let _ = result.recv_timeout(Duration::from_secs(30));
        }
    }

    fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }

    /// Only a termination signal cancels a job while the window is open.
    fn is_cancelled(&self) -> bool {
        matches!(self, Self::Running { job, .. } if job.is_cancelled())
    }

    #[cfg(test)]
    fn error(&self) -> Option<&str> {
        match self {
            Self::Error(message) => Some(message),
            _ => None,
        }
    }

    /// Waits for the job after the window is gone, and tells the desktop how it
    /// goes: the progress, a button to cancel, and the result.
    fn finish_in_background(
        &self,
        name: &str,
        notify: impl FnOnce(&str, i32, Arc<Job>) -> Notifier,
    ) {
        let Self::Running { job, result, .. } = self else {
            return;
        };
        let percent = || (job.fraction() * 100.0).round() as i32;
        let title = format!("Upscaling {name}");
        let mut notifier = notify(&title, percent(), job.clone());
        let outcome = loop {
            match result.recv_timeout(Duration::from_millis(250)) {
                Err(RecvTimeoutError::Timeout) => {
                    notifier.progress(&title, percent(), job.noted().as_deref())
                }
                other => break other,
            }
        };
        // A window that was closed does not show what went wrong on the way.
        // How long it takes does not matter any more.
        let noted = job.noted();
        let body = noted.as_deref().and_then(|note| {
            note.lines()
                .find(|line| !line.starts_with(crate::upscale::SLOW))
        });
        match outcome {
            Ok(Ok(path)) => notifier.finish(&format!("Saved {}", file_name(&path)), body),
            Ok(Err(_)) if job.is_cancelled() => notifier.close(),
            Ok(Err(message)) => notifier.finish(&format!("Upscaling failed: {message}"), body),
            Err(_) => notifier.finish("Upscaling failed: stopped unexpectedly.", body),
        }
    }

    /// The user may start a job: nothing is running and nothing was saved yet.
    fn is_ready(&self) -> bool {
        matches!(self, Self::Idle | Self::Error(_))
    }

    /// Closes the window a moment after the file was saved.
    fn close_when_done(&self, ctx: &egui::Context, delay: Duration) {
        if let Self::Success { done, .. } = self {
            match delay.checked_sub(done.elapsed()) {
                Some(left) if !left.is_zero() => ctx.request_repaint_after(left),
                _ => close(ctx),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Format wheel
// ---------------------------------------------------------------------------

struct WheelApp {
    input: PathBuf,
    /// File name, kind and size, as shown in the center.
    name: String,
    details: String,
    kind: Kind,
    formats: Vec<&'static str>,
    /// The formats as written on the ring, and UPSCALE after them for pictures
    /// and videos.
    labels: Vec<String>,
    status: Status,
    options: ConvertOptions,
    /// An option menu replaces the formats on the ring.
    menu: Option<Menu>,
    /// When the menu opened or was left. Clicks right after it are ignored: the
    /// options appear under the mouse, which may be in the middle of a double click.
    menu_changed: Option<Instant>,
    /// How large the picture or video is, which the upscale menu shows.
    size: Size,
    /// The window was closed with the button that lets the job go on.
    background: bool,
    /// What the last job was, for the words when it fails.
    last_was_upscale: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Menu {
    GifLength,
    Upscale,
}

impl Menu {
    fn title(self) -> &'static str {
        match self {
            Self::GifLength => "GIF length",
            Self::Upscale => "Upscale to",
        }
    }

    /// The two upscale options are large, the six lengths are like the formats.
    fn font_size(self) -> f32 {
        match self {
            Self::GifLength => 19.0,
            Self::Upscale => 24.0,
        }
    }
}

/// One option of a menu on the ring.
struct Choice {
    text: String,
    caption: Option<String>,
    /// An option that is dimmed cannot be picked.
    enabled: bool,
}

impl Choice {
    fn segment(&self) -> Segment<'_> {
        Segment {
            text: &self.text,
            caption: self.caption.as_deref(),
            enabled: self.enabled,
        }
    }
}

/// How long clicks are ignored after the menu changed.
const MENU_SETTLE: Duration = Duration::from_millis(300);

/// The size of the source, which takes a moment to find out for a video.
enum Size {
    Unknown,
    Asked(Receiver<Option<(u32, u32)>>),
    Known(Option<(u32, u32)>),
}

const UPSCALES: [Scale; 2] = [Scale::Two, Scale::Four];
const UPSCALE_LABEL: &str = "UPSCALE";

/// Pictures and videos can be made larger.
fn upscale_offered(kind: Kind) -> bool {
    matches!(kind, Kind::Image | Kind::Video)
}

impl WheelApp {
    fn new(input: PathBuf, kind: Kind) -> Self {
        let size = std::fs::metadata(&input).map_or(0, |meta| meta.len());
        let formats = wheel_formats(&input, kind);
        let mut labels: Vec<String> = formats.iter().map(|ext| ext.to_uppercase()).collect();
        if upscale_offered(kind) {
            labels.push(UPSCALE_LABEL.into());
        }
        Self {
            name: file_name(&input),
            details: format!("{} · {}", kind.label(), human_size(size)),
            labels,
            formats,
            input,
            kind,
            status: Status::Idle,
            options: ConvertOptions::default(),
            menu: None,
            menu_changed: None,
            size: Size::Unknown,
            background: false,
            last_was_upscale: false,
        }
    }

    fn start_conversion(&mut self, ctx: &egui::Context, ext: &'static str) {
        self.menu = None;
        self.last_was_upscale = false;
        let input = self.input.clone();
        let options = self.options;
        self.status = Status::start(ctx, ext, move |job| {
            let convert = || {
                let output = reserve_output(&input, ext, None)?;
                convert_file(&input, &output, options, job).map(|()| output)
            };
            convert().map_err(|err| format!("{err:#}"))
        });
    }

    fn start_upscale(&mut self, ctx: &egui::Context, scale: Scale) {
        self.menu = None;
        self.last_was_upscale = true;
        let input = self.input.clone();
        self.status = Status::launch(ctx, "upscale", Some(scale), move |job| {
            let upscale = || {
                let ext = upscaled_extension(&input);
                let output = reserve_output(&input, &ext, Some(scale.suffix()))?;
                upscale_file(&input, &output, scale, job).map(|()| output)
            };
            upscale().map_err(|err| format!("{err:#}"))
        });
    }

    /// Finds out how large the source is, for the sizes that the menu shows.
    fn ask_size(&mut self, ctx: &egui::Context) {
        if !matches!(self.size, Size::Unknown) {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let (input, repaint) = (self.input.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = sender.send(upscale_probe(&input));
            repaint.request_repaint();
        });
        self.size = Size::Asked(receiver);
    }

    fn poll_size(&mut self) {
        if let Size::Asked(receiver) = &self.size {
            match receiver.try_recv() {
                Ok(size) => self.size = Size::Known(size),
                Err(TryRecvError::Disconnected) => self.size = Size::Known(None),
                Err(TryRecvError::Empty) => {}
            }
        }
    }

    fn known_size(&self) -> Option<(u32, u32)> {
        match self.size {
            Size::Known(size) => size,
            _ => None,
        }
    }

    /// The options of a menu.
    fn choices(&self, menu: Menu) -> Vec<Choice> {
        match menu {
            Menu::GifLength => gif_choices(),
            Menu::Upscale => upscale_choices(&self.input, self.known_size()),
        }
    }

    fn open_menu(&mut self, ctx: &egui::Context, menu: Menu) {
        self.menu = Some(menu);
        self.menu_changed = Some(Instant::now());
        // The new ring is hovered at the pointer, which has not moved.
        ctx.request_repaint();
    }

    fn leave_menu(&mut self, ctx: &egui::Context) {
        self.menu = None;
        self.menu_changed = Some(Instant::now());
        ctx.request_repaint();
    }

    fn paint(&mut self, ctx: &egui::Context) {
        let center = ctx.screen_rect().center();
        let painter = ctx.layer_painter(egui::LayerId::background());
        let (pointer, clicked) =
            ctx.input(|input| (input.pointer.hover_pos(), input.pointer.primary_clicked()));
        // Not remembered: a click that is ignored is gone.
        let clicked = clicked
            && self
                .menu_changed
                .is_none_or(|at| at.elapsed() >= MENU_SETTLE);
        // The ring rests while a job runs.
        let interactive = self.status.is_ready();
        let choices = self.menu.map(|menu| self.choices(menu));
        let count = choices.as_ref().map_or(self.labels.len(), Vec::len);
        let hovered = pointer
            .filter(|_| interactive)
            .and_then(|pos| segment_at(pos, center, count))
            .filter(|index| {
                choices
                    .as_ref()
                    .is_none_or(|choices| choices[*index].enabled)
            });

        paint_backing(&painter, center);
        match (&choices, self.menu) {
            (Some(choices), Some(menu)) => paint_segments(
                &painter,
                center,
                choices.iter().map(Choice::segment),
                hovered,
                menu.font_size(),
            ),
            _ => paint_segments(
                &painter,
                center,
                self.labels.iter().map(|text| Segment::plain(text)),
                hovered,
                19.0,
            ),
        }
        paint_center(&painter, center);
        if self.can_go_on_in_background() {
            // Room for the button: the name alone, higher up.
            center_label(&painter, center, -56.0, 16.0, TEXT, &self.name);
        } else {
            center_label(&painter, center, -34.0, 19.0, TEXT, &self.name);
            label(&painter, center, -10.0, 11.0, MUTED, &self.details);
        }

        let on_center = pointer.is_some_and(|pos| center.distance(pos) < CENTER_RADIUS);
        if let Some(menu) = self.menu {
            center_label(&painter, center, 24.0, 13.0, FAINT, menu.title());
            center_label(
                &painter,
                center,
                52.0,
                10.5,
                FAINT,
                "Click here or Esc to go back",
            );
            if !clicked {
                return;
            }
            match (menu, hovered) {
                (Menu::GifLength, Some(index)) => {
                    self.options.gif_seconds = GIF_LENGTHS[index];
                    self.start_conversion(ctx, "gif");
                }
                (Menu::Upscale, Some(index)) => self.start_upscale(ctx, UPSCALES[index]),
                (_, None) if on_center => self.leave_menu(ctx),
                _ => {}
            }
            return;
        }
        self.paint_status(&painter, center);

        let on_pill = pointer.is_some_and(|pos| background_pill(center).contains(pos));
        if self.can_go_on_in_background() {
            paint_background_pill(&painter, center, on_pill);
            if clicked && on_pill {
                self.background = true;
                close(ctx);
                return;
            }
        }

        if !clicked {
            return;
        }
        if let Some(index) = hovered {
            if let Some(ext) = self.formats.get(index).copied() {
                if needs_gif_length(self.kind, ext) {
                    self.open_menu(ctx, Menu::GifLength);
                } else {
                    self.start_conversion(ctx, ext);
                }
            } else {
                self.ask_size(ctx);
                self.open_menu(ctx, Menu::Upscale);
            }
        } else if !self.status.is_running() && on_center {
            close(ctx);
        }
    }

    /// Upscaling takes long, so it may go on without the window.
    fn can_go_on_in_background(&self) -> bool {
        matches!(
            self.status,
            Status::Running {
                upscale: Some(_),
                ..
            }
        )
    }

    fn paint_status(&self, painter: &egui::Painter, center: egui::Pos2) {
        let text = |y, size, color, text: &str| center_label(painter, center, y, size, color, text);
        match &self.status {
            Status::Idle => {
                text(24.0, 13.0, FAINT, "Pick a format");
                text(52.0, 10.5, FAINT, "Esc to cancel");
            }
            Status::Running {
                upscale: Some(scale),
                started,
                job,
                ..
            } => {
                let title = format!("Upscaling {}…", scale_text(*scale));
                text(UPSCALING_TITLE_Y, 13.0, ACCENT, &title);
                // From the latest start, when the work had to begin again.
                let elapsed = job.elapsed_since(*started);
                let fraction = job.fraction();
                let left = time_left(elapsed, fraction);
                // Something the user should know: shown while nothing else is,
                // and later in place of the hint to cancel.
                let note = job.noted();
                let mut lines = note.as_deref().unwrap_or_default().lines();
                let (first, second) = (lines.next(), lines.next());
                paint_progress_with(
                    painter,
                    center,
                    UPSCALING_BAR_Y,
                    fraction,
                    elapsed,
                    first.unwrap_or("loading the upscaler…"),
                    left.as_deref(),
                );
                match (first, second) {
                    (Some(first), Some(second)) => {
                        if fraction > 0.0 {
                            text(UPSCALING_NOTE_Y, 10.5, MUTED, first);
                        }
                        text(UPSCALING_HINT_Y, 10.5, MUTED, second);
                    }
                    (Some(first), None) if fraction > 0.0 => {
                        text(UPSCALING_HINT_Y, 10.5, MUTED, first)
                    }
                    _ => text(UPSCALING_HINT_Y, 10.5, FAINT, "Esc to cancel"),
                }
            }
            Status::Running {
                label,
                started,
                job,
                ..
            } => {
                let title = format!("Converting to {}…", label.to_uppercase());
                text(14.0, 13.0, ACCENT, &title);
                let elapsed = started.elapsed().as_secs_f32();
                paint_progress(painter, center, 40.0, job.fraction(), elapsed, "working…");
                text(86.0, 10.5, FAINT, "Esc to cancel");
            }
            Status::Success { saved, .. } => {
                text(16.0, 14.0, SUCCESS, "Saved");
                paint_full_bar(painter, center, 42.0);
                text(62.0, 11.0, MUTED, saved);
            }
            Status::Error(message) => {
                let failed = if self.last_was_upscale {
                    "Upscaling failed"
                } else {
                    "Conversion failed"
                };
                text(20.0, 13.0, ERROR, failed);
                text(42.0, 10.0, MUTED, message);
                text(62.0, 10.0, FAINT, "Pick another format to retry");
            }
        }
    }
}

impl App for WheelApp {
    fn update(&mut self, ctx: &egui::Context) {
        // `on_exit` waits for the cleanup.
        if self.status.is_cancelled() {
            close(ctx);
            return;
        }
        self.status.poll();
        self.poll_size();
        if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            // Back out of a menu before closing.
            if self.menu.is_some() {
                self.leave_menu(ctx);
            } else {
                close(ctx);
                return;
            }
        }
        self.paint(ctx);
        if self.status.is_running() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        self.status
            .close_when_done(ctx, Duration::from_millis(1100));
    }

    fn reaction(&self, now: Instant) -> Reaction {
        // Not while a job runs: that takes a click on a button, or Esc. The
        // options of a menu appear under the mouse, which may be in the middle
        // of a double click.
        let settling = self
            .menu_changed
            .is_some_and(|at| now.saturating_duration_since(at) < MENU_SETTLE);
        match self.status {
            Status::Idle | Status::Error(_) if !settling => Reaction::Close,
            _ => Reaction::Ignore,
        }
    }

    fn on_exit(&mut self) {
        // Only the button lets a job go on. Any other way to close stops it.
        if self.background {
            self.status
                .finish_in_background(&self.name, Notifier::start);
        } else {
            self.status.cancel();
        }
    }
}

/// Where the parts of the running view of an upscale are, from the center.
const UPSCALING_TITLE_Y: f32 = -28.0;
const UPSCALING_BAR_Y: f32 = -4.0;
const UPSCALING_HINT_Y: f32 = 46.0;
/// The first line of a note that has two.
const UPSCALING_NOTE_Y: f32 = 32.0;
const BACKGROUND_PILL_Y: f32 = 78.0;

/// "2×" or "4×".
fn scale_text(scale: Scale) -> String {
    format!("{}×", scale.factor())
}

/// How long is left, once enough is done to tell: "45 s left", "4 min left",
/// "1 h 20 min left". Rounded, so that it does not jump about.
fn time_left(elapsed: f32, fraction: f32) -> Option<String> {
    // Work of hours should not take minutes to say so.
    let known = fraction >= 0.02 || (elapsed >= 30.0 && fraction >= 0.003);
    if elapsed < 3.0 || !known {
        return None;
    }
    let seconds = (elapsed * (1.0 - fraction.min(1.0)) / fraction).max(0.0);
    Some(if seconds < 60.0 {
        let rounded = ((seconds / 5.0).round() as u32 * 5).max(5);
        format!("{rounded} s left")
    } else if seconds < 3600.0 {
        format!("{} min left", (seconds / 60.0).ceil() as u32)
    } else {
        let minutes = ((seconds / 300.0).round() as u32) * 5;
        match (minutes / 60, minutes % 60) {
            (hours, 0) => format!("{hours} h left"),
            (hours, minutes) => format!("{hours} h {minutes} min left"),
        }
    })
}

/// Target formats for a file, without the one it already has.
fn wheel_formats(input: &Path, kind: Kind) -> Vec<&'static str> {
    let source = match extension_of(input).as_str() {
        "jpeg" => "jpg".into(),
        "tif" => "tiff".into(),
        other => other.to_string(),
    };
    let all: &[&'static str] = match kind {
        Kind::Image => &["png", "jpg", "webp", "bmp", "gif", "tiff"],
        Kind::Audio => &["mp3", "wav", "flac", "ogg", "m4a", "aac"],
        Kind::Video => &["mp4", "webm", "mkv", "gif", "mp3", "wav"],
        Kind::Model => &["glb", "obj", "stl", "ply"],
        Kind::Other => &[],
    };
    all.iter()
        .copied()
        // Photos can always target GIF, even when the source already is a GIF:
        // re-encoding flattens an animation to a single frame.
        .filter(|ext| *ext != source || (kind == Kind::Image && *ext == "gif"))
        .collect()
}

/// The six GIF lengths.
fn gif_choices() -> Vec<Choice> {
    GIF_LENGTHS
        .iter()
        .map(|&seconds| Choice {
            text: if seconds >= 60 {
                format!("{} min", seconds / 60)
            } else {
                format!("{seconds} s")
            },
            caption: None,
            enabled: true,
        })
        .collect()
}

/// 2× and 4×, each with the size that it makes, once known, or dimmed and
/// marked when the result would be too large.
fn upscale_choices(input: &Path, size: Option<(u32, u32)>) -> Vec<Choice> {
    UPSCALES
        .iter()
        .map(|scale| {
            let verdict = size.map(|size| upscale_limit(input, size, *scale));
            let too_large = matches!(verdict, Some(Err(_)));
            let factor = scale.factor() as u32;
            let caption = match size {
                _ if too_large => Some("too large".to_string()),
                Some((width, height)) => Some(format!("{} × {}", width * factor, height * factor)),
                None => None,
            };
            Choice {
                text: scale_text(*scale),
                caption,
                enabled: !too_large,
            }
        })
        .collect()
}

/// The button that lets a running upscale go on without the window.
fn background_pill(center: egui::Pos2) -> egui::Rect {
    egui::Rect::from_center_size(
        center + egui::vec2(0.0, BACKGROUND_PILL_Y),
        egui::vec2(170.0, 22.0),
    )
}

fn paint_background_pill(painter: &egui::Painter, center: egui::Pos2, hovered: bool) {
    let pill = background_pill(center);
    let (fill, color) = if hovered {
        (SEGMENT_HOVER, egui::Color32::WHITE)
    } else {
        (SEGMENT, LABEL)
    };
    painter.rect_filled(pill, egui::Rounding::same(11.0), fill);
    label(
        painter,
        pill.center(),
        0.0,
        10.5,
        color,
        "Keep going in the background",
    );
}

/// GIF length matters only when clipping a video; image→GIF is a still image.
fn needs_gif_length(kind: Kind, ext: &str) -> bool {
    kind == Kind::Video && ext.eq_ignore_ascii_case("gif")
}

// ---------------------------------------------------------------------------
// Link wheel (YouTube downloads)
// ---------------------------------------------------------------------------

struct LinkWheelApp {
    url: String,
    status: Status,
    focused_once: bool,
    /// Set when a file is dropped onto the wheel: switches to the file wheel.
    file_app: Option<WheelApp>,
    /// A file is being dragged over the wheel.
    hovering: bool,
}

impl LinkWheelApp {
    fn new() -> Self {
        Self::with_clipboard(capture::clipboard_text())
    }

    /// Tests give the text, so that they do not read the user's clipboard.
    fn with_clipboard(text: Option<String>) -> Self {
        // A copied link is the common case: pre-fill it so the wheel is ready
        // to download as soon as it opens.
        let url = text
            .and_then(|text| youtube::normalize_youtube_url(&text))
            .unwrap_or_default();
        Self {
            url,
            status: Status::Idle,
            focused_once: false,
            file_app: None,
            hovering: false,
        }
    }

    fn drop_hover_active(&self, ctx: &egui::Context) -> bool {
        self.status.is_ready() && ctx.input(|input| !input.raw.hovered_files.is_empty())
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|input| {
            let files = input.raw.dropped_files.iter();
            files.filter_map(|file| file.path.clone()).collect()
        });
        if dropped.is_empty() || !self.status.is_ready() {
            return;
        }
        match first_convertible_file(&dropped) {
            Some((path, kind)) => self.file_app = Some(WheelApp::new(path, kind)),
            None => self.status = Status::Error("Unsupported file type.".into()),
        }
    }

    fn start_download(&mut self, ctx: &egui::Context, action: LinkAction) {
        self.status = match youtube::normalize_youtube_url(&self.url) {
            Some(url) => Status::start(ctx, action.label(), move |job| {
                youtube::download(action, &url, job)
            }),
            None => Status::Error("Paste a YouTube link first.".into()),
        };
    }

    fn show_input(&mut self, ctx: &egui::Context, center: egui::Pos2) {
        if !self.status.is_ready() || self.drop_hover_active(ctx) {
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
                                    .desired_width(224.0)
                                    .font(egui::FontId::proportional(12.5))
                                    .text_color(TEXT)
                                    .hint_text(
                                        egui::RichText::new("Paste a YouTube link")
                                            .size(12.0)
                                            .color(FAINT),
                                    )
                                    .margin(egui::vec2(12.0, 10.0)),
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
        let center = ctx.screen_rect().center();
        let painter = ctx.layer_painter(egui::LayerId::background());
        paint_backing(&painter, center);

        if self.drop_hover_active(ctx) {
            paint_drop_target(ctx, &painter, center);
            return;
        }

        let (pointer, clicked) =
            ctx.input(|input| (input.pointer.hover_pos(), input.pointer.primary_clicked()));
        let hovered = pointer
            .filter(|_| self.status.is_ready())
            .and_then(|pos| segment_at(pos, center, LINK_ACTIONS.len()));
        let labels = LINK_ACTIONS
            .iter()
            .map(|action| Segment::plain(action.label()));
        paint_segments(&painter, center, labels, hovered, 17.0);
        if clicked && let Some(index) = hovered {
            self.start_download(ctx, LINK_ACTIONS[index]);
        }
        paint_center(&painter, center);

        let text =
            |y, size, color, text: &str| center_label(&painter, center, y, size, color, text);
        match &self.status {
            Status::Idle => text(38.0, 10.5, FAINT, "or drop a file here"),
            Status::Running {
                label,
                started,
                job,
                ..
            } => {
                text(-22.0, 13.0, ACCENT, &format!("Downloading {label}…"));
                let elapsed = started.elapsed().as_secs_f32();
                paint_progress(
                    &painter,
                    center,
                    10.0,
                    job.fraction(),
                    elapsed,
                    "contacting YouTube…",
                );
            }
            Status::Success { saved, .. } => {
                text(-10.0, 15.0, SUCCESS, "Saved");
                paint_full_bar(&painter, center, 18.0);
                text(40.0, 11.0, MUTED, saved);
            }
            Status::Error(message) => text(38.0, 10.0, ERROR, message),
        }
    }
}

impl App for LinkWheelApp {
    fn update(&mut self, ctx: &egui::Context) {
        if self.file_app.is_none() {
            self.hovering = ctx.input(|input| !input.raw.hovered_files.is_empty());
            self.handle_dropped_files(ctx);
        }
        if let Some(file_app) = &mut self.file_app {
            file_app.update(ctx);
            return;
        }

        if self.status.is_cancelled() {
            close(ctx);
            return;
        }
        self.status.poll();
        if !self.status.is_running() && ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            close(ctx);
            return;
        }
        self.paint(ctx);
        self.show_input(ctx, ctx.screen_rect().center());
        if self.status.is_running() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        self.status
            .close_when_done(ctx, Duration::from_millis(1800));
    }

    fn reaction(&self, now: Instant) -> Reaction {
        if let Some(file_app) = &self.file_app {
            return file_app.reaction(now);
        }
        match self.status {
            // Files are dragged from a file manager, and pressing on the file is
            // a click outside: the window finds out where the focus went.
            Status::Idle | Status::Error(_) if !self.hovering => Reaction::Ask,
            _ => Reaction::Ignore,
        }
    }

    fn on_exit(&mut self) {
        self.status.cancel();
        if let Some(file_app) = &mut self.file_app {
            file_app.on_exit();
        }
    }
}

fn paint_drop_target(ctx: &egui::Context, painter: &egui::Painter, center: egui::Pos2) {
    let name = ctx.input(|input| {
        let mut files = input.raw.hovered_files.iter();
        files.find_map(|file| file.path.as_deref().map(file_name))
    });
    let name = name.unwrap_or_else(|| "image · audio · video · 3D".into());
    let outline = egui::Stroke::new(2.0_f32, ACCENT);
    painter.circle(center, CENTER_RADIUS, CARD, outline);
    label(painter, center, -14.0, 15.0, TEXT, "Drop to convert");
    center_label(painter, center, 14.0, 10.5, MUTED, &name);
}

/// Picks the first dropped entry that the converter can handle.
fn first_convertible_file(paths: &[PathBuf]) -> Option<(PathBuf, Kind)> {
    paths.iter().find_map(|path| {
        let kind = Kind::from_path(path);
        (path.is_file() && kind != Kind::Other).then(|| (path.clone(), kind))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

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
    fn gif_length_is_offered_only_for_video_to_gif() {
        assert!(needs_gif_length(Kind::Video, "gif"));
        assert!(needs_gif_length(Kind::Video, "GIF"));
        assert!(!needs_gif_length(Kind::Image, "gif"));
        assert!(!needs_gif_length(Kind::Video, "mp4"));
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
        app.options.gif_seconds = 1;
        app.start_conversion(&egui::Context::default(), "gif");

        let deadline = Instant::now() + Duration::from_secs(20);
        while app.status.is_running() {
            assert!(Instant::now() < deadline, "wheel conversion timed out");
            std::thread::sleep(Duration::from_millis(20));
            app.status.poll();
        }
        if let Status::Error(message) = &app.status {
            panic!("wheel conversion failed: {message}");
        }
        assert!(dir.join("clip.gif").is_file());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wheel_formats_skip_the_source_extension() {
        let formats = |name: &str| {
            let path = Path::new(name);
            wheel_formats(path, Kind::from_path(path))
        };
        assert_eq!(
            formats("picture.PNG"),
            ["jpg", "webp", "bmp", "gif", "tiff"]
        );
        assert_eq!(formats("clip.mp4"), ["webm", "mkv", "gif", "mp3", "wav"]);
        // A GIF photo can still target GIF: that flattens it to one frame.
        assert!(formats("animated.gif").contains(&"gif"));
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

        let ctx = egui::Context::default();
        ctx.begin_frame(egui::RawInput {
            dropped_files: vec![egui::DroppedFile {
                path: Some(photo.clone()),
                ..Default::default()
            }],
            ..Default::default()
        });
        let mut app = LinkWheelApp::with_clipboard(None);
        app.handle_dropped_files(&ctx);
        let file_app = app.file_app.as_ref().unwrap();
        assert_eq!(file_app.input, photo);
        assert!(file_app.formats.contains(&"jpg"));

        let _ = fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // Clicks outside the wheel
    // ------------------------------------------------------------------

    fn running() -> Status {
        let (_sender, result) = mpsc::channel();
        Status::Running {
            label: "png",
            upscale: None,
            started: Instant::now(),
            job: Arc::new(Job::default()),
            result,
        }
    }

    fn saved() -> Status {
        Status::Success {
            saved: "a.png".into(),
            done: Instant::now(),
        }
    }

    #[test]
    fn a_click_outside_closes_an_idle_format_wheel_but_not_a_busy_one() {
        let now = Instant::now();
        let mut app = WheelApp::new(PathBuf::from("a.png"), Kind::Image);
        assert_eq!(app.reaction(now), Reaction::Close);
        app.status = Status::Error("broken".into());
        assert_eq!(app.reaction(now), Reaction::Close);
        // A job is stopped only by Esc, or by the button.
        app.status = running();
        assert_eq!(app.reaction(now), Reaction::Ignore);
        app.status = saved();
        assert_eq!(app.reaction(now), Reaction::Ignore);
    }

    #[test]
    fn a_menu_that_just_changed_ignores_clicks_like_the_ring_does() {
        let now = Instant::now();
        let mut app = WheelApp::new(PathBuf::from("a.mp4"), Kind::Video);
        app.menu = Some(Menu::GifLength);
        app.menu_changed = Some(now);
        assert_eq!(app.reaction(now), Reaction::Ignore);
        assert_eq!(app.reaction(now + MENU_SETTLE / 2), Reaction::Ignore);
        // A menu that is open closes, once it has settled.
        assert_eq!(app.reaction(now + MENU_SETTLE), Reaction::Close);
    }

    #[test]
    fn the_link_wheel_asks_where_the_click_went() {
        let now = Instant::now();
        let mut app = LinkWheelApp::with_clipboard(None);
        assert_eq!(app.reaction(now), Reaction::Ask);
        app.status = Status::Error("Paste a YouTube link first.".into());
        assert_eq!(app.reaction(now), Reaction::Ask);
        // A file hovers over it: it is being dropped.
        app.status = Status::Idle;
        app.hovering = true;
        assert_eq!(app.reaction(now), Reaction::Ignore);
        app.hovering = false;
        // A download is not stopped by a click.
        app.status = running();
        assert_eq!(app.reaction(now), Reaction::Ignore);
        app.status = saved();
        assert_eq!(app.reaction(now), Reaction::Ignore);
    }

    #[test]
    fn the_file_wheel_inside_the_link_wheel_closes_unless_it_works() {
        let now = Instant::now();
        let mut app = LinkWheelApp::with_clipboard(None);
        app.file_app = Some(WheelApp::new(PathBuf::from("a.png"), Kind::Image));
        assert_eq!(app.reaction(now), Reaction::Close);
        app.file_app.as_mut().unwrap().status = running();
        assert_eq!(app.reaction(now), Reaction::Ignore);
        // A file hovering cannot matter any more: the file is chosen.
        app.file_app.as_mut().unwrap().status = Status::Idle;
        app.hovering = true;
        assert_eq!(app.reaction(now), Reaction::Close);
    }

    // ------------------------------------------------------------------
    // Upscaling
    // ------------------------------------------------------------------

    #[test]
    fn upscale_is_offered_for_pictures_and_videos_and_comes_last() {
        assert!(upscale_offered(Kind::Image) && upscale_offered(Kind::Video));
        assert!(!upscale_offered(Kind::Audio) && !upscale_offered(Kind::Model));
        let labels = |name: &str| {
            let path = PathBuf::from(name);
            WheelApp::new(path.clone(), Kind::from_path(&path)).labels
        };
        let picture = labels("a.png");
        assert_eq!(picture.last().map(String::as_str), Some("UPSCALE"));
        assert_eq!(picture.len(), 6);
        assert_eq!(labels("a.mov").len(), 7);
        assert!(!labels("a.mp3").contains(&"UPSCALE".to_string()));
        assert!(!labels("a.stl").contains(&"UPSCALE".to_string()));
    }

    #[test]
    fn time_left_is_told_once_enough_is_done_and_rounded() {
        assert_eq!(time_left(2.0, 0.5), None);
        assert_eq!(time_left(10.0, 0.01), None);
        assert_eq!(time_left(40.0, 0.002), None);
        assert_eq!(time_left(36.0, 0.005).as_deref(), Some("2 h left"));
        // Half done after 100 s: 100 s left, which is 2 minutes.
        assert_eq!(time_left(100.0, 0.5).as_deref(), Some("2 min left"));
        assert_eq!(time_left(30.0, 0.4).as_deref(), Some("45 s left"));
        assert_eq!(time_left(30.0, 0.99).as_deref(), Some("5 s left"));
        assert_eq!(time_left(120.0, 0.5).as_deref(), Some("2 min left"));
        assert_eq!(time_left(100.0, 0.25).as_deref(), Some("5 min left"));
        assert_eq!(time_left(1200.0, 0.2).as_deref(), Some("1 h 20 min left"));
        assert_eq!(time_left(3600.0, 0.5).as_deref(), Some("1 h left"));
    }

    #[test]
    fn the_menus_have_their_options() {
        let gif = gif_choices();
        let texts: Vec<_> = gif.iter().map(|choice| choice.text.as_str()).collect();
        assert_eq!(texts, ["3 s", "5 s", "10 s", "15 s", "30 s", "1 min"]);
        assert!(
            gif.iter()
                .all(|choice| choice.enabled && choice.caption.is_none())
        );

        let picture = Path::new("a.jpg");
        let waiting = upscale_choices(picture, None);
        assert_eq!(waiting.len(), 2);
        assert!(
            waiting
                .iter()
                .all(|choice| choice.enabled && choice.caption.is_none())
        );
        assert_eq!(waiting[0].text, "2×");
        assert_eq!(waiting[1].text, "4×");

        let known = upscale_choices(picture, Some((1920, 1080)));
        assert_eq!(known[0].caption.as_deref(), Some("3840 × 2160"));
        assert_eq!(known[1].caption.as_deref(), Some("7680 × 4320"));

        // 4x of this is over 65535 pixels for a JPEG, 2x is not.
        let large = upscale_choices(picture, Some((20000, 100)));
        assert!(large[0].enabled && !large[1].enabled);
        assert_eq!(large[1].caption.as_deref(), Some("too large"));
    }

    /// The width that a text takes at a size.
    fn text_width(ctx: &egui::Context, text: &str, size: f32) -> f32 {
        ctx.fonts(|fonts| {
            fonts
                .layout_no_wrap(text.into(), egui::FontId::proportional(size), TEXT)
                .size()
                .x
        })
    }

    #[test]
    fn the_texts_of_the_center_disc_fit_inside_it() {
        let ctx = egui::Context::default();
        let center = egui::pos2(280.0, 280.0);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let inside = |at: egui::Pos2, text: &str, size: f32| {
                let half = text_width(ctx, text, size) / 2.0;
                for corner in [
                    at + egui::vec2(-half, -size / 2.0),
                    at + egui::vec2(half, -size / 2.0),
                    at + egui::vec2(-half, size / 2.0),
                    at + egui::vec2(half, size / 2.0),
                ] {
                    assert!(corner.distance(center) < CENTER_RADIUS - 6.0, "{text}");
                }
            };
            // The menus.
            inside(center + egui::vec2(0.0, 24.0), "Upscale to", 13.0);
            inside(center + egui::vec2(0.0, 24.0), "GIF length", 13.0);
            inside(
                center + egui::vec2(0.0, 52.0),
                "Click here or Esc to go back",
                10.5,
            );
            // The running view.
            inside(
                center + egui::vec2(0.0, 23.0),
                "100% · 1 h 55 min left",
                10.5,
            );
            inside(
                center + egui::vec2(0.0, 23.0),
                "loading the upscaler…",
                10.5,
            );
            inside(center + egui::vec2(0.0, -24.0), "Upscaling 4×…", 13.0);
            let pill = background_pill(center);
            inside(pill.center(), "Keep going in the background", 10.5);
            assert!(text_width(ctx, "Keep going in the background", 10.5) < pill.width() - 16.0);
            for corner in [
                pill.left_top(),
                pill.right_top(),
                pill.left_bottom(),
                pill.right_bottom(),
            ] {
                assert!(corner.distance(center) < CENTER_RADIUS);
            }
            // What the user is told while it runs, in place of the hint to cancel.
            let mut too_wide = Vec::new();
            for note in [
                "First time: testing your graphics card…",
                "This will be slow: using the processor",
                "This will be slow: no graphics card found",
                "This will be slow: no working GPU driver",
                "This will be slow: no dedicated graphics card",
                "The graphics card failed",
                "Your processor is faster than the card",
                "Old AMD card: needs the amdgpu driver",
                "AMD driver failed the test: update it",
                "For your NVIDIA card install nvidia-utils",
                "For your NVIDIA card install nvidia-470xx-utils",
                "For your NVIDIA card install nvidia-580xx-utils",
                "No NVIDIA driver: install nvidia-580xx-dkms",
                "No NVIDIA driver: install nvidia-470xx-dkms",
                "For your NVIDIA card install libnvidia-gl-580",
                "For your NVIDIA card install nvidia-vulkan-icd",
                "For your AMD card install mesa-vulkan-drivers",
                "Your NVIDIA card is too old for Vulkan",
                "NVIDIA driver updated: restart your PC",
                "No access to Intel card: join group render",
                "No access to AMD card: join group render",
                "No driver for your NVIDIA card",
                "Install vulkan-icd-loader",
                "The Vulkan loader is missing",
                "NVIDIA driver crashed: trying again",
                "Graphics driver crashed: trying again",
                "NVIDIA card failed: using the AMD one",
                "NVIDIA card failed: using another one",
            ] {
                let room = center_room(UPSCALING_HINT_Y, 10.5);
                let caption = center_room(UPSCALING_BAR_Y + 21.0, 10.5);
                let width = text_width(ctx, note, 10.5);
                if width > room.min(caption) {
                    too_wide.push(format!("{note} ({width} of {})", room.min(caption)));
                }
            }
            assert!(too_wide.is_empty(), "{too_wide:#?}");
            // Pills and lines do not run into each other.
            let bar = center.y + UPSCALING_BAR_Y + 21.0 + 6.0;
            assert!(pill.top() > bar && pill.top() > center.y + UPSCALING_HINT_Y + 6.0);
            assert!(center.y + UPSCALING_BAR_Y > center.y + UPSCALING_TITLE_Y + 10.0);
        });
    }

    // ------------------------------------------------------------------
    // The option menus on the ring, driven like the window does
    // ------------------------------------------------------------------

    const CENTER: egui::Pos2 = egui::pos2(WHEEL_SIZE / 2.0, WHEEL_SIZE / 2.0);

    /// Runs one frame with these events and tells whether it asked to close.
    fn frame(app: &mut WheelApp, ctx: &egui::Context, events: Vec<egui::Event>) -> bool {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::splat(WHEEL_SIZE),
            )),
            events,
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| app.update(ctx));
        output
            .viewport_output
            .values()
            .flat_map(|viewport| &viewport.commands)
            .any(|command| matches!(command, egui::ViewportCommand::Close))
    }

    fn click(app: &mut WheelApp, ctx: &egui::Context, pos: egui::Pos2) -> bool {
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(
            app,
            ctx,
            vec![egui::Event::PointerMoved(pos), button(true), button(false)],
        )
    }

    fn escape(app: &mut WheelApp, ctx: &egui::Context) -> bool {
        let key = |pressed| egui::Event::Key {
            key: egui::Key::Escape,
            pressed,
            repeat: false,
            modifiers: Default::default(),
        };
        frame(app, ctx, vec![key(true), key(false)])
    }

    /// The middle of a segment of a ring with `count` segments.
    fn spot(index: usize, count: usize) -> egui::Pos2 {
        let (start, end) = segment_angles(index, count, 0.0);
        CENTER + egui::Vec2::angled((start + end) * 0.5) * ((INNER_RADIUS + OUTER_RADIUS) * 0.5)
    }

    fn settle() {
        std::thread::sleep(MENU_SETTLE + Duration::from_millis(40));
    }

    /// A wheel for a file in `dir`, with fonts ready.
    fn open_wheel(dir: &Path, name: &str, kind: Kind) -> (WheelApp, egui::Context) {
        let path = dir.join(name);
        fs::write(&path, b"not really a file").unwrap();
        let ctx = egui::Context::default();
        let mut app = WheelApp::new(path, kind);
        frame(&mut app, &ctx, Vec::new());
        (app, ctx)
    }

    /// The UPSCALE segment is last: the sixth of six for a picture.
    fn open_upscale(app: &mut WheelApp, ctx: &egui::Context) {
        assert!(!click(app, ctx, spot(5, 6)));
        assert_eq!(app.menu, Some(Menu::Upscale));
    }

    #[test]
    fn a_double_click_on_a_menu_opening_does_nothing_more() {
        let dir = temp_dir("double-open");
        let (mut app, ctx) = open_wheel(&dir, "photo.jpg", Kind::Image);
        open_upscale(&mut app, &ctx);
        // The second click lands on 2x, which is where the mouse is now.
        let before = app.menu_changed;
        assert!(!click(&mut app, &ctx, spot(5, 6)));
        assert_eq!(app.menu, Some(Menu::Upscale));
        assert!(app.status.is_ready());
        assert_eq!(app.menu_changed, before);
        // Later it is a real click, and nothing was remembered from the first.
        settle();
        assert!(!click(&mut app, &ctx, spot(5, 6)));
        assert!(matches!(
            app.status,
            Status::Running {
                upscale: Some(Scale::Two),
                ..
            }
        ));
        app.on_exit();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_double_click_in_the_center_goes_back_but_does_not_close() {
        let dir = temp_dir("double-back");
        let (mut app, ctx) = open_wheel(&dir, "photo.jpg", Kind::Image);
        open_upscale(&mut app, &ctx);
        settle();
        assert!(!click(&mut app, &ctx, CENTER));
        assert_eq!(app.menu, None);
        // The second click of the double click.
        assert!(!click(&mut app, &ctx, CENTER));
        assert_eq!(app.menu, None);
        settle();
        assert!(click(&mut app, &ctx, CENTER));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn escape_goes_back_from_a_menu_and_then_closes() {
        let dir = temp_dir("escape");
        let (mut app, ctx) = open_wheel(&dir, "clip.mp4", Kind::Video);
        // GIF is the third format of a video, and UPSCALE the sixth.
        assert!(!click(&mut app, &ctx, spot(2, 6)));
        assert_eq!(app.menu, Some(Menu::GifLength));
        assert!(!escape(&mut app, &ctx));
        assert_eq!(app.menu, None);
        assert!(escape(&mut app, &ctx));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_menu_option_starts_the_job_with_that_choice() {
        let dir = temp_dir("pick");
        let (mut app, ctx) = open_wheel(&dir, "photo.jpg", Kind::Image);
        open_upscale(&mut app, &ctx);
        settle();
        // 2x is the left half, 4x the right one.
        assert!(!click(&mut app, &ctx, CENTER + egui::vec2(200.0, 0.0)));
        assert!(matches!(
            app.status,
            Status::Running {
                upscale: Some(Scale::Four),
                ..
            }
        ));
        assert_eq!(app.menu, None);
        app.on_exit();

        let (mut app, ctx) = open_wheel(&dir, "clip.mp4", Kind::Video);
        assert!(!click(&mut app, &ctx, spot(2, 6)));
        settle();
        assert!(!click(&mut app, &ctx, spot(3, 6)));
        assert_eq!(app.options.gif_seconds, 15);
        assert!(matches!(
            app.status,
            Status::Running {
                label: "gif",
                upscale: None,
                ..
            }
        ));
        assert_eq!(app.menu, None);
        app.on_exit();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_option_that_is_too_large_cannot_be_clicked() {
        let dir = temp_dir("too-large");
        let (mut app, ctx) = open_wheel(&dir, "photo.jpg", Kind::Image);
        app.size = Size::Known(Some((20000, 100)));
        open_upscale(&mut app, &ctx);
        settle();
        assert!(!click(&mut app, &ctx, CENTER + egui::vec2(200.0, 0.0)));
        assert_eq!(app.menu, Some(Menu::Upscale));
        assert!(app.status.is_ready());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_background_pill_is_only_for_running_upscales() {
        let ctx = egui::Context::default();
        let mut app = WheelApp::new(PathBuf::from("a.png"), Kind::Image);
        assert!(!app.can_go_on_in_background());
        app.status = Status::start(&ctx, "png", |_| Err("x".into()));
        assert!(!app.can_go_on_in_background());
        app.status = Status::launch(&ctx, "upscale", Some(Scale::Two), |_| Err("x".into()));
        assert!(app.can_go_on_in_background());
    }

    fn picture(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        image::RgbImage::from_fn(40, 30, |x, y| image::Rgb([x as u8 * 5, y as u8 * 7, 90]))
            .save(&path)
            .unwrap();
        path
    }

    fn wait_until_done(app: &mut WheelApp) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while app.status.is_running() {
            assert!(Instant::now() < deadline, "the upscale timed out");
            std::thread::sleep(Duration::from_millis(20));
            app.status.poll();
        }
    }

    #[test]
    fn the_wheel_upscales_and_names_the_result() {
        let Some(_turn) = crate::upscale::testing::take_turn() else {
            return;
        };
        let dir = temp_dir("upscale");
        let input = picture(&dir, "photo.png");
        let mut app = WheelApp::new(input, Kind::Image);
        let ctx = egui::Context::default();
        // The sizes are looked up in the background.
        app.ask_size(&ctx);
        while matches!(app.size, Size::Asked(_)) {
            std::thread::sleep(Duration::from_millis(10));
            app.poll_size();
        }
        assert_eq!(app.known_size(), Some((40, 30)));

        app.start_upscale(&ctx, Scale::Two);
        wait_until_done(&mut app);
        assert!(
            matches!(app.status, Status::Success { .. }),
            "{:?}",
            app.status.error()
        );
        assert_eq!(
            image::open(dir.join("photo_upscaled-2x.png"))
                .unwrap()
                .width(),
            80
        );
        // The same again does not overwrite.
        app.start_upscale(&ctx, Scale::Four);
        wait_until_done(&mut app);
        assert_eq!(
            image::open(dir.join("photo_upscaled-4x.png"))
                .unwrap()
                .width(),
            160
        );
        app.start_upscale(&ctx, Scale::Two);
        wait_until_done(&mut app);
        assert!(dir.join("photo_upscaled-2x-1.png").is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_job_that_goes_on_in_the_background_reports_on_the_desktop() {
        use crate::notify::testing::{Call, calls, service};
        let Some(_turn) = crate::upscale::testing::take_turn() else {
            return;
        };
        let Some((bus, _service, log)) = service() else {
            return;
        };
        let dir = temp_dir("background");
        let input = picture(&dir, "photo.png");
        let mut app = WheelApp::new(input.clone(), Kind::Image);
        app.start_upscale(&egui::Context::default(), Scale::Two);
        let connect =
            |title: &str, percent, job| Notifier::connect(Some(bus.connect()), title, percent, job);
        app.status.finish_in_background(&app.name, connect);
        let last = calls(&log).pop();
        let Some(Call::Notify { summary, .. }) = last else {
            panic!("{last:?}");
        };
        assert_eq!(summary, "Saved photo_upscaled-2x.png");
        assert!(dir.join("photo_upscaled-2x.png").is_file());

        // Cancelled: the notification is taken away and nothing is left.
        let mut app = WheelApp::new(input, Kind::Image);
        app.start_upscale(&egui::Context::default(), Scale::Four);
        if let Status::Running { job, .. } = &app.status {
            job.cancel();
        }
        app.status.finish_in_background(&app.name, connect);
        assert!(matches!(calls(&log).last(), Some(Call::Close(_))));
        assert!(!dir.join("photo_upscaled-4x.png").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // Pictures of the wheel, for looking at and for the documentation
    // ------------------------------------------------------------------

    /// Draws the wheel off screen, as twice as large as it is on a normal
    /// screen, and saves it with its transparent corners as a PNG.
    fn render(app: &mut impl App, pointer: Option<egui::Pos2>, path: &Path) {
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(2.0);
        let mut canvas = crate::raster::Canvas::default();
        let side = (2.0 * WHEEL_SIZE) as usize;
        let mut draw = |events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::splat(WHEEL_SIZE),
                )),
                max_texture_side: Some(1024),
                events,
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| app.update(ctx));
            canvas.draw((side, side), output, &ctx);
        };
        // The first frame lays out the fonts and the pointer arrives in the next.
        draw(Vec::new());
        draw(pointer.map(egui::Event::PointerMoved).into_iter().collect());
        draw(Vec::new());
        let bytes = canvas.bytes(canvas.everything());
        let mut picture = image::RgbaImage::new(side as u32, side as u32);
        for (pixel, found) in picture.pixels_mut().zip(bytes.as_chunks::<4>().0) {
            let [blue, green, red, alpha] = *found;
            // Premultiplied to straight alpha.
            let straight = |channel: u8| {
                if alpha == 0 {
                    0
                } else {
                    (u32::from(channel) * 255 / u32::from(alpha)).min(255) as u8
                }
            };
            *pixel = image::Rgba([straight(red), straight(green), straight(blue), alpha]);
        }
        picture.save(path).unwrap();
    }

    #[test]
    #[ignore]
    fn render_the_wheels() {
        let dir = PathBuf::from(std::env::var("WHEEL_RENDER_DIR").unwrap());
        fs::create_dir_all(&dir).unwrap();
        let center = egui::pos2(WHEEL_SIZE / 2.0, WHEEL_SIZE / 2.0);
        let at = |x: f32, y: f32| Some(center + egui::vec2(x, y));
        let file = |name: &str, kind| {
            let path = dir.join(name);
            let _ = fs::write(&path, vec![0; 458_138]);
            WheelApp::new(path, kind)
        };
        // The middle of the left and the right half.
        let half = |right: bool| at(if right { 200.0 } else { -200.0 }, 0.0);

        // The ring, with the new segment last, and hovered.
        let mut image = file("photo.jpg", Kind::Image);
        // The segment that was hovered in the old picture, to compare.
        render(&mut image, None, &dir.join("ring-image.png"));
        render(
            &mut image,
            at(0.0, -200.0),
            &dir.join("ring-image-hover.png"),
        );
        let mut video = file("clip.mov", Kind::Video);
        let last = segment_angles(video.labels.len() - 1, video.labels.len(), 0.0);
        let angle = (last.0 + last.1) / 2.0;
        let on_upscale = center + egui::Vec2::angled(angle) * 200.0;
        render(&mut video, Some(on_upscale), &dir.join("ring-video-7.png"));

        // The upscale menu, waiting for the size, with sizes, and with a 4x that is too large.
        let mut photo = file("photo.jpg", Kind::Image);
        photo.menu = Some(Menu::Upscale);
        render(&mut photo, None, &dir.join("menu-waiting.png"));
        photo.size = Size::Known(Some((1920, 1080)));
        render(&mut photo, half(false), &dir.join("menu-sizes-2x.png"));
        render(&mut photo, half(true), &dir.join("menu-sizes-4x.png"));
        photo.size = Size::Known(Some((20000, 100)));
        render(&mut photo, half(true), &dir.join("menu-too-large.png"));
        render(&mut photo, half(false), &dir.join("menu-too-large-2x.png"));
        let mut gif = file("clip.mp4", Kind::Video);
        gif.menu = Some(Menu::GifLength);
        // The fourth length, hovered.
        render(&mut gif, Some(spot(3, 6)), &dir.join("menu-gif.png"));
        // As in the documentation.
        let mut holiday = file("holiday.mp4", Kind::Video);
        holiday.details = "Video · 83.6 MB".into();
        holiday.menu = Some(Menu::GifLength);
        render(&mut holiday, Some(spot(1, 6)), &dir.join("doc-gif.png"));

        // Running, with the time left and the button; saved; failed.
        let ctx = egui::Context::default();
        let mut running = file("clip.mp4", Kind::Video);
        let (_keep, result) = mpsc::channel();
        let job = Arc::new(Job::default());
        job.report(0.37);
        running.status = Status::Running {
            label: "upscale",
            upscale: Some(Scale::Four),
            started: Instant::now() - Duration::from_secs(340),
            job: job.clone(),
            result,
        };
        render(
            &mut running,
            at(0.0, BACKGROUND_PILL_Y),
            &dir.join("running.png"),
        );
        let (_keep, result) = mpsc::channel();
        running.status = Status::Running {
            label: "upscale",
            upscale: Some(Scale::Two),
            started: Instant::now(),
            job: Arc::new(Job::default()),
            result,
        };
        render(&mut running, None, &dir.join("running-start.png"));
        // With a note: while it loads, and later in place of the hint.
        let (_keep, result) = mpsc::channel();
        let noted = Arc::new(Job::default());
        noted.note(Some("First time: testing your graphics card…".into()));
        running.status = Status::Running {
            label: "upscale",
            upscale: Some(Scale::Two),
            started: Instant::now(),
            job: noted.clone(),
            result,
        };
        render(&mut running, None, &dir.join("running-note-start.png"));
        noted.note(Some(
            "This will be slow: no working GPU driver\nFor your AMD card install mesa-vulkan-drivers"
                .into(),
        ));
        render(&mut running, None, &dir.join("running-slow-start.png"));
        noted.report(0.37);
        render(&mut running, None, &dir.join("running-note.png"));
        running.status = Status::Success {
            saved: "clip_upscaled-2x.mp4".into(),
            done: Instant::now(),
        };
        render(&mut running, None, &dir.join("saved.png"));
        running.last_was_upscale = true;
        running.status = Status::Error("The result would be larger than 8K.".into());
        render(&mut running, None, &dir.join("error.png"));
        let _ = ctx;
    }
}
