//! The two wheel windows.
//!
//! The format wheel converts one file: its target formats form a ring around
//! the mouse cursor, and clicking one converts with the default options. The
//! link wheel downloads a YouTube link instead, or becomes a format wheel when
//! a file is dropped onto it. Both close once the file is saved.

use crate::convert::{
    ConvertOptions, Kind, convert_file, extension_of, file_name, human_size, unique_output,
};
use crate::job::Job;
use crate::ring::*;
use crate::youtube::{self, LINK_ACTIONS, LinkAction};
use crate::{capture, daemon, desktop};
use eframe::egui;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

const GIF_LENGTHS: [u32; 6] = [3, 5, 10, 15, 30, 60];

// kezdő picsa (lwk cooked ngl ts pmo)

/// Opens the format wheel for a file, or for a copied one when none is given.
/// Does nothing without a supported file.
pub fn run_wheel(input: Option<PathBuf>) -> eframe::Result<()> {
    let Some(input) = input.or_else(capture::file_from_clipboard) else {
        return Ok(());
    };
    match Kind::from_path(&input) {
        Kind::Other => Ok(()),
        kind => open_window(WheelApp::new(input, kind)),
    }
}

/// Opens the link wheel, through the warm daemon when possible.
pub fn run_links() -> eframe::Result<()> {
    if !daemon::is_child() && daemon::open_links() {
        return Ok(());
    }
    open_window(LinkWheelApp::new())
}

/// Opens the format wheel for the file selected in the focused file manager.
pub fn run_trigger() -> eframe::Result<()> {
    match capture::selected_file() {
        // Children of the daemon already start fast, so open it right here.
        Some(path) if daemon::is_child() || !daemon::open_wheel(&path) => run_wheel(Some(path)),
        _ => Ok(()),
    }
}

fn open_window(app: impl eframe::App + 'static) -> eframe::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Hyprland Converter")
        .with_app_id(desktop::WHEEL_CLASS)
        .with_inner_size([WHEEL_SIZE, WHEEL_SIZE])
        // A fixed size also makes tiling compositors float the window.
        .with_min_inner_size([WHEEL_SIZE, WHEEL_SIZE])
        .with_max_inner_size([WHEEL_SIZE, WHEEL_SIZE])
        .with_resizable(false)
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top();
    let cursor = desktop::cursor();
    if let Some(cursor) = &cursor {
        viewport = viewport.with_position(cursor.wheel_position(WHEEL_SIZE));
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "Hyprland Converter",
        options,
        Box::new(move |_| {
            let placed = desktop::place_wheel(WHEEL_SIZE, cursor.clone());
            Box::new(Window {
                app,
                cursor: cursor.filter(|_| !placed),
            })
        }),
    )
}

/// Corrects the position of a wheel that had to place itself.
struct Window<A> {
    app: A,
    cursor: Option<desktop::Cursor>,
}

impl<A: eframe::App> eframe::App for Window<A> {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // X11 scaling makes the wheel larger and is only known by now.
        let scale = ctx.pixels_per_point();
        if let Some(cursor) = self.cursor.take()
            && scale != 1.0
        {
            let [x, y] = cursor.wheel_position(WHEEL_SIZE * scale);
            let position = egui::pos2(x / scale, y / scale);
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(position));
        }
        self.app.update(ctx, frame);
    }

    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        self.app.on_exit(gl);
    }

    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        self.app.clear_color(visuals)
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
        let job = Arc::new(Job::default());
        let (sender, result) = mpsc::channel();
        let (worker_job, repaint) = (job.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = sender.send(work(&worker_job));
            repaint.request_repaint();
        });
        Self::Running {
            label,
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

    /// Stops the job when the window closes and gives it a moment to remove its
    /// unfinished file.
    fn cancel(&self) {
        if let Self::Running { job, result, .. } = self {
            job.cancel();
            let _ = result.recv_timeout(Duration::from_secs(3));
        }
    }

    fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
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
    /// The formats as written on the ring.
    labels: Vec<String>,
    status: Status,
    options: ConvertOptions,
    /// The GIF length chooser is open.
    choosing_gif: bool,
}

impl WheelApp {
    fn new(input: PathBuf, kind: Kind) -> Self {
        let size = std::fs::metadata(&input).map_or(0, |meta| meta.len());
        let formats = wheel_formats(&input, kind);
        Self {
            name: file_name(&input),
            details: format!("{} · {}", kind.label(), human_size(size)),
            labels: formats.iter().map(|ext| ext.to_uppercase()).collect(),
            formats,
            input,
            kind,
            status: Status::Idle,
            options: ConvertOptions::default(),
            choosing_gif: false,
        }
    }

    fn start_conversion(&mut self, ctx: &egui::Context, ext: &'static str) {
        self.choosing_gif = false;
        let input = self.input.clone();
        let options = self.options;
        self.status = Status::start(ctx, ext, move |job| {
            let output = unique_output(&input, ext);
            convert_file(&input, &output, options, job)
                .map(|()| output)
                .map_err(|err| format!("{err:#}"))
        });
    }

    fn paint(&mut self, ctx: &egui::Context) {
        let center = ctx.screen_rect().center();
        let painter = ctx.layer_painter(egui::LayerId::background());
        let (pointer, clicked) =
            ctx.input(|input| (input.pointer.hover_pos(), input.pointer.primary_clicked()));
        // The ring rests while the GIF length chooser is open or a job runs.
        let interactive = self.status.is_ready() && !self.choosing_gif;
        let hovered = pointer
            .filter(|_| interactive)
            .and_then(|pos| segment_at(pos, center, self.formats.len()));

        paint_backing(&painter, center);
        paint_segments(
            &painter,
            center,
            self.labels.iter().map(String::as_str),
            hovered,
            19.0,
        );
        paint_center(&painter, center);
        center_label(&painter, center, -34.0, 19.0, TEXT, &self.name);
        label(&painter, center, -10.0, 11.0, MUTED, &self.details);

        if self.choosing_gif {
            let length = pointer.and_then(|pos| gif_length_at(pos, center));
            paint_gif_chooser(&painter, center, length);
            if clicked && let Some(seconds) = length {
                self.options.gif_seconds = seconds;
                self.start_conversion(ctx, "gif");
            }
            return;
        }
        self.paint_status(&painter, center);

        if !clicked {
            return;
        }
        if let Some(index) = hovered {
            let ext = self.formats[index];
            if needs_gif_length(self.kind, ext) {
                self.choosing_gif = true;
                ctx.request_repaint();
            } else {
                self.start_conversion(ctx, ext);
            }
        } else if !self.status.is_running()
            && pointer.is_some_and(|pos| center.distance(pos) < CENTER_RADIUS)
        {
            close(ctx);
        }
    }

    fn paint_status(&self, painter: &egui::Painter, center: egui::Pos2) {
        let text = |y, size, color, text: &str| center_label(painter, center, y, size, color, text);
        match &self.status {
            Status::Idle => {
                text(24.0, 13.0, FAINT, "Pick a format");
                text(52.0, 10.5, FAINT, "Esc to cancel");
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
                text(20.0, 13.0, ERROR, "Conversion failed");
                text(42.0, 10.0, MUTED, message);
                text(62.0, 10.0, FAINT, "Pick another format to retry");
            }
        }
    }
}

impl eframe::App for WheelApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.status.poll();
        if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            // Back out of the GIF length chooser before closing.
            if !std::mem::take(&mut self.choosing_gif) {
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

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.status.cancel();
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }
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

fn paint_gif_chooser(painter: &egui::Painter, center: egui::Pos2, hovered: Option<u32>) {
    label(painter, center, 11.0, 13.0, MUTED, "GIF length");
    for (seconds, pill) in gif_choice_rects(center) {
        let (fill, color) = if hovered == Some(seconds) {
            (SEGMENT_HOVER, egui::Color32::WHITE)
        } else {
            (SEGMENT, LABEL)
        };
        painter.rect_filled(pill, egui::Rounding::same(10.0), fill);
        label(
            painter,
            pill.center(),
            0.0,
            12.5,
            color,
            format!("{seconds}s"),
        );
    }
    label(painter, center, 99.0, 10.5, FAINT, "Esc to go back");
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

fn gif_length_at(pointer: egui::Pos2, center: egui::Pos2) -> Option<u32> {
    gif_choice_rects(center)
        .into_iter()
        .find(|(_, pill)| pill.contains(pointer))
        .map(|(seconds, _)| seconds)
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

impl eframe::App for LinkWheelApp {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if self.file_app.is_none() {
            self.handle_dropped_files(ctx);
        }
        if let Some(file_app) = &mut self.file_app {
            file_app.update(ctx, frame);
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

    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        self.status.cancel();
        if let Some(file_app) = &mut self.file_app {
            file_app.on_exit(gl);
        }
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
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
}
