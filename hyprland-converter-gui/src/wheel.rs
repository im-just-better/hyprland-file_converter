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

/// Shows what `prepare` returns. It runs while the window is being set up.
fn open_window<A: App>(prepare: impl FnOnce() -> Option<A> + Send) -> anyhow::Result<()> {
    window::run(
        || Some((prepare()?, desktop::cursor())),
        |cursor| desktop::place_wheel(WHEEL_SIZE, cursor),
    )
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
        job::cancel_on_termination(job.clone());
        let percent = || (job.fraction() * 100.0).round() as i32;
        let title = format!("Upscaling {name}");
        let mut notifier = notify(&title, percent(), job.clone());
        let outcome = loop {
            match result.recv_timeout(Duration::from_millis(250)) {
                Err(RecvTimeoutError::Timeout) => notifier.progress(&title, percent()),
                other => break other,
            }
        };
        match outcome {
            Ok(Ok(path)) => notifier.finish(&format!("Saved {}", file_name(&path))),
            Ok(Err(_)) if job.is_cancelled() => notifier.close(),
            Ok(Err(message)) => notifier.finish(&format!("Upscaling failed: {message}")),
            Err(_) => notifier.finish("Upscaling failed: stopped unexpectedly."),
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
    /// A chooser takes the center, and the ring rests.
    chooser: Option<Chooser>,
    /// How large the picture or video is, which the upscale chooser shows.
    size: Size,
    /// The window was closed with the button that lets the job go on.
    background: bool,
    /// What the last job was, for the words when it fails.
    last_was_upscale: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Chooser {
    GifLength,
    Upscale,
}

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
            chooser: None,
            size: Size::Unknown,
            background: false,
            last_was_upscale: false,
        }
    }

    fn start_conversion(&mut self, ctx: &egui::Context, ext: &'static str) {
        self.chooser = None;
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
        self.chooser = None;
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

    /// Finds out how large the source is, for the sizes that the chooser shows.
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

    /// The pills of the chooser that is open.
    fn choices(&self, center: egui::Pos2) -> Vec<Choice> {
        match self.chooser {
            Some(Chooser::GifLength) => gif_choices(center),
            Some(Chooser::Upscale) => upscale_choices(center, &self.input, self.known_size()),
            None => Vec::new(),
        }
    }

    fn paint(&mut self, ctx: &egui::Context) {
        let center = ctx.screen_rect().center();
        let painter = ctx.layer_painter(egui::LayerId::background());
        let (pointer, clicked) =
            ctx.input(|input| (input.pointer.hover_pos(), input.pointer.primary_clicked()));
        // The ring rests while a chooser is open or a job runs.
        let interactive = self.status.is_ready() && self.chooser.is_none();
        let hovered = pointer
            .filter(|_| interactive)
            .and_then(|pos| segment_at(pos, center, self.labels.len()));

        paint_backing(&painter, center);
        paint_segments(
            &painter,
            center,
            self.labels.iter().map(String::as_str),
            hovered,
            19.0,
        );
        paint_center(&painter, center);
        if self.can_go_on_in_background() {
            // Room for the button: the name alone, higher up.
            center_label(&painter, center, -56.0, 16.0, TEXT, &self.name);
        } else {
            center_label(&painter, center, -34.0, 19.0, TEXT, &self.name);
            label(&painter, center, -10.0, 11.0, MUTED, &self.details);
        }

        if let Some(chooser) = self.chooser {
            let choices = self.choices(center);
            let at = pointer.and_then(|pos| choice_at(&choices, pos));
            let (title, hint) = match chooser {
                Chooser::GifLength => (("GIF length", 11.0), ("Esc to go back", 99.0)),
                Chooser::Upscale => (("Upscale to", 11.0), ("Esc to go back", 99.0)),
            };
            paint_choices(&painter, center, title, &choices, at, hint);
            if clicked && let Some(index) = at {
                match chooser {
                    Chooser::GifLength => {
                        self.options.gif_seconds = GIF_LENGTHS[index];
                        self.start_conversion(ctx, "gif");
                    }
                    Chooser::Upscale => self.start_upscale(ctx, UPSCALES[index]),
                }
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
                    self.chooser = Some(Chooser::GifLength);
                    ctx.request_repaint();
                } else {
                    self.start_conversion(ctx, ext);
                }
            } else {
                self.ask_size(ctx);
                self.chooser = Some(Chooser::Upscale);
                ctx.request_repaint();
            }
        } else if !self.status.is_running()
            && pointer.is_some_and(|pos| center.distance(pos) < CENTER_RADIUS)
        {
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
                let elapsed = started.elapsed().as_secs_f32();
                let fraction = job.fraction();
                let left = time_left(elapsed, fraction);
                paint_progress_with(
                    painter,
                    center,
                    UPSCALING_BAR_Y,
                    fraction,
                    elapsed,
                    "loading the upscaler…",
                    left.as_deref(),
                );
                text(UPSCALING_HINT_Y, 10.5, FAINT, "Esc to cancel");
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
        self.status.poll();
        self.poll_size();
        if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            // Back out of a chooser before closing.
            if self.chooser.take().is_none() {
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
const BACKGROUND_PILL_Y: f32 = 78.0;

/// "2×" or "4×".
fn scale_text(scale: Scale) -> String {
    format!("{}×", scale.factor())
}

/// How long is left, once enough is done to tell: "45 s left", "4 min left",
/// "1 h 20 min left". Rounded, so that it does not jump about.
fn time_left(elapsed: f32, fraction: f32) -> Option<String> {
    if elapsed < 3.0 || fraction < 0.02 {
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

/// The six GIF lengths as pills.
fn gif_choices(center: egui::Pos2) -> Vec<Choice> {
    gif_choice_rects(center)
        .into_iter()
        .map(|(seconds, rect)| Choice {
            rect,
            text: format!("{seconds}s"),
            caption: None,
            enabled: true,
        })
        .collect()
}

/// The pill under the pointer that may be picked.
fn choice_at(choices: &[Choice], pointer: egui::Pos2) -> Option<usize> {
    choices
        .iter()
        .position(|choice| choice.enabled && choice.rect.contains(pointer))
}

/// Where the two upscale pills are: side by side in the middle of the disc.
fn upscale_choice_rects(center: egui::Pos2) -> [egui::Rect; 2] {
    const WIDTH: f32 = 84.0;
    const HEIGHT: f32 = 32.0;
    const GAP: f32 = 12.0;
    let left = -(2.0 * WIDTH + GAP) / 2.0;
    std::array::from_fn(|index| {
        let x = left + index as f32 * (WIDTH + GAP);
        egui::Rect::from_min_size(center + egui::vec2(x, 26.0), egui::vec2(WIDTH, HEIGHT))
    })
}

/// The pills for 2× and 4×, each with the size that it makes, once known, or
/// dimmed and marked when the result would be too large.
fn upscale_choices(center: egui::Pos2, input: &Path, size: Option<(u32, u32)>) -> Vec<Choice> {
    let rects = upscale_choice_rects(center);
    UPSCALES
        .iter()
        .zip(rects)
        .map(|(scale, rect)| {
            let verdict = size.map(|size| upscale_limit(input, size, *scale));
            let too_large = matches!(verdict, Some(Err(_)));
            let factor = scale.factor() as u32;
            let caption = match size {
                _ if too_large => Some("too large".to_string()),
                Some((width, height)) => Some(format!("{} × {}", width * factor, height * factor)),
                None => None,
            };
            Choice {
                rect,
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

/// Positions the six GIF-length pills in two rows inside the center disc.
fn gif_choice_rects(center: egui::Pos2) -> [(u32, egui::Rect); GIF_LENGTHS.len()] {
    const COLUMNS: usize = 3;
    const WIDTH: f32 = 58.0;
    const HEIGHT: f32 = 24.0;
    const GAP_X: f32 = 7.0;
    const GAP_Y: f32 = 6.0;
    let total_width = COLUMNS as f32 * WIDTH + (COLUMNS as f32 - 1.0) * GAP_X;
    let start_x = center.x - total_width / 2.0;
    let start_y = center.y + 27.0;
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

// ---------------------------------------------------------------------------
// Link wheel (YouTube downloads)
// ---------------------------------------------------------------------------

struct LinkWheelApp {
    url: String,
    status: Status,
    focused_once: bool,
    /// Set when a file is dropped onto the wheel: switches to the file wheel.
    file_app: Option<WheelApp>,
}

impl LinkWheelApp {
    fn new() -> Self {
        // A copied link is the common case: pre-fill it so the wheel is ready
        // to download as soon as it opens.
        let url = capture::clipboard_text()
            .and_then(|text| youtube::normalize_youtube_url(&text))
            .unwrap_or_default();
        Self {
            url,
            status: Status::Idle,
            focused_once: false,
            file_app: None,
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
        let labels = LINK_ACTIONS.iter().map(|action| action.label());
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
            self.handle_dropped_files(ctx);
        }
        if let Some(file_app) = &mut self.file_app {
            file_app.update(ctx);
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
    fn gif_length_hit_testing_matches_pills() {
        let center = egui::pos2(280.0, 280.0);
        let choices = gif_choices(center);
        for (index, choice) in choices.iter().enumerate() {
            assert_eq!(choice_at(&choices, choice.rect.center()), Some(index));
        }
        assert_eq!(choice_at(&choices, center), None);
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
        let mut app = LinkWheelApp::new();
        app.handle_dropped_files(&ctx);
        let file_app = app.file_app.as_ref().unwrap();
        assert_eq!(file_app.input, photo);
        assert!(file_app.formats.contains(&"jpg"));

        let _ = fs::remove_dir_all(&dir);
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
    fn upscale_choices_show_sizes_and_dim_what_is_too_large() {
        let center = egui::pos2(280.0, 280.0);
        let picture = Path::new("a.jpg");
        let waiting = upscale_choices(center, picture, None);
        assert_eq!(waiting.len(), 2);
        assert!(
            waiting
                .iter()
                .all(|choice| choice.enabled && choice.caption.is_none())
        );
        assert_eq!(waiting[0].text, "2×");
        assert_eq!(waiting[1].text, "4×");

        let known = upscale_choices(center, picture, Some((1920, 1080)));
        assert_eq!(known[0].caption.as_deref(), Some("3840 × 2160"));
        assert_eq!(known[1].caption.as_deref(), Some("7680 × 4320"));

        // 4x of this is over 65535 pixels for a JPEG, 2x is not.
        let large = upscale_choices(center, picture, Some((20000, 100)));
        assert!(large[0].enabled && !large[1].enabled);
        assert_eq!(large[1].caption.as_deref(), Some("too large"));
        // A pill that cannot be picked cannot be clicked either.
        assert_eq!(choice_at(&large, large[1].rect.center()), None);
        assert_eq!(choice_at(&large, large[0].rect.center()), Some(0));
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
    fn the_upscale_texts_fit_inside_the_center_disc() {
        let ctx = egui::Context::default();
        let center = egui::pos2(280.0, 280.0);
        let mut checked = 0;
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
            // The chooser: pills, their captions and the lines around them.
            let choices = upscale_choices(center, Path::new("a.mp4"), Some((7680, 4320)));
            for choice in &choices {
                for corner in [
                    choice.rect.left_top(),
                    choice.rect.right_top(),
                    choice.rect.left_bottom(),
                    choice.rect.right_bottom(),
                ] {
                    assert!(corner.distance(center) < CENTER_RADIUS);
                }
                inside(choice.rect.center(), &choice.text, 12.5);
                let at = choice.rect.center_bottom() + egui::vec2(0.0, 13.0);
                inside(at, "15360 × 8640", 10.5);
                inside(at, "too large", 10.5);
                checked += 3;
            }
            inside(center + egui::vec2(0.0, 11.0), "Upscale to", 13.0);
            inside(center + egui::vec2(0.0, 99.0), "Esc to go back", 10.5);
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
            // Pills and lines do not run into each other.
            let bar = center.y + UPSCALING_BAR_Y + 21.0 + 6.0;
            assert!(pill.top() > bar && pill.top() > center.y + UPSCALING_HINT_Y + 6.0);
            assert!(center.y + UPSCALING_BAR_Y > center.y + UPSCALING_TITLE_Y + 10.0);
            assert!(choices[0].rect.right() < choices[1].rect.left());
        });
        assert_eq!(checked, 6);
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
        let upscale_pill = |app: &WheelApp, scale: usize| app.choices(center)[scale].rect.center();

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

        // The chooser, waiting for the size, with sizes, and with a 4x that is too large.
        let mut photo = file("photo.jpg", Kind::Image);
        photo.chooser = Some(Chooser::Upscale);
        render(&mut photo, None, &dir.join("chooser-waiting.png"));
        photo.size = Size::Known(Some((1920, 1080)));
        let hover = upscale_pill(&photo, 0);
        render(&mut photo, Some(hover), &dir.join("chooser-sizes.png"));
        let hover = upscale_pill(&photo, 1);
        render(&mut photo, Some(hover), &dir.join("chooser-sizes-4x.png"));
        photo.size = Size::Known(Some((20000, 100)));
        let hover = upscale_pill(&photo, 1);
        render(&mut photo, Some(hover), &dir.join("chooser-too-large.png"));
        let mut clip = file("clip.mp4", Kind::Video);
        clip.chooser = Some(Chooser::Upscale);
        clip.size = Size::Known(Some((3840, 2160)));
        let hover = upscale_pill(&clip, 0);
        render(&mut clip, Some(hover), &dir.join("chooser-video-8k.png"));
        let mut gif = file("clip.mp4", Kind::Video);
        gif.chooser = Some(Chooser::GifLength);
        render(&mut gif, at(0.0, 40.0), &dir.join("chooser-gif.png"));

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
