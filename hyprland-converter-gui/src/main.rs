use anyhow::{Context, Result, bail};
use eframe::egui;
use image::{DynamicImage, ImageFormat};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

mod mesh;
mod wheel;

const IMAGE_FORMATS: &[&str] = &["png", "jpg", "jpeg", "bmp", "gif", "webp", "tiff"];
const AUDIO_FORMATS: &[&str] = &["mp3", "wav", "flac", "aac", "ogg", "m4a", "wma"];
const VIDEO_FORMATS: &[&str] = &[
    "mp4", "mov", "avi", "mkv", "wmv", "webm", "flv", "mpg", "mpeg",
];
const MODEL_FORMATS: &[&str] = &["glb", "obj", "stl", "ply"];
const MODEL_INPUT_FORMATS: &[&str] = &["glb", "gltf", "obj", "stl", "ply"];

// ---------------------------------------------------------------------------
// Theme
// ---------------------------------------------------------------------------

pub(crate) const BG_TOP: egui::Color32 = egui::Color32::from_rgb(9, 12, 20);
pub(crate) const BG_BOTTOM: egui::Color32 = egui::Color32::from_rgb(16, 20, 32);
pub(crate) const CARD: egui::Color32 = egui::Color32::from_rgb(21, 26, 38);
pub(crate) const CARD_ALT: egui::Color32 = egui::Color32::from_rgb(28, 35, 50);
pub(crate) const BORDER: egui::Color32 = egui::Color32::from_rgb(40, 49, 69);
pub(crate) const TEXT: egui::Color32 = egui::Color32::from_rgb(232, 236, 245);
pub(crate) const MUTED: egui::Color32 = egui::Color32::from_rgb(143, 153, 174);
pub(crate) const FAINT: egui::Color32 = egui::Color32::from_rgb(92, 102, 124);
pub(crate) const ACCENT: egui::Color32 = egui::Color32::from_rgb(110, 139, 255);
pub(crate) const ACCENT_SOFT: egui::Color32 = egui::Color32::from_rgb(42, 53, 90);
pub(crate) const SUCCESS: egui::Color32 = egui::Color32::from_rgb(61, 220, 151);
pub(crate) const ERROR: egui::Color32 = egui::Color32::from_rgb(255, 107, 122);
pub(crate) const WARN: egui::Color32 = egui::Color32::from_rgb(255, 200, 92);
pub(crate) const MODEL_ACCENT: egui::Color32 = egui::Color32::from_rgb(167, 139, 250);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    Image,
    Audio,
    Video,
    Model,
    Other,
}

impl Kind {
    pub(crate) fn from_path(path: &Path) -> Self {
        match extension_of(path).as_str() {
            ext if ext == "tif" || IMAGE_FORMATS.contains(&ext) => Kind::Image,
            ext if AUDIO_FORMATS.contains(&ext) => Kind::Audio,
            ext if VIDEO_FORMATS.contains(&ext) => Kind::Video,
            ext if MODEL_INPUT_FORMATS.contains(&ext) => Kind::Model,
            _ => Kind::Other,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Kind::Image => "Image",
            Kind::Audio => "Audio",
            Kind::Video => "Video",
            Kind::Model => "3D model",
            Kind::Other => "Unknown",
        }
    }
}

enum Status {
    Idle,
    Info(String),
    Running,
    Success(String),
    Error(String),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ConvertOptions {
    /// Length of the GIF clip in seconds (first N seconds of the video).
    pub(crate) gif_seconds: u32,
    pub(crate) gif_fps: u32,
    pub(crate) gif_width: u32,
}

impl Default for ConvertOptions {
    fn default() -> Self {
        Self {
            gif_seconds: 10,
            gif_fps: 12,
            gif_width: 480,
        }
    }
}

struct ConverterApp {
    input_file: Option<PathBuf>,
    kind: Kind,
    output_format: String,
    /// Exact output path chosen with "Change". Ignored if its extension no
    /// longer matches `output_format`.
    output_override: Option<PathBuf>,
    overwrite: bool,
    last_dir: PathBuf,
    status: Status,
    job: Option<Receiver<std::result::Result<PathBuf, String>>>,
    progress: Option<Arc<AtomicU32>>,
    /// Native Wayland + winit < 0.31 cannot deliver file drops.
    wayland_drop_unsupported: bool,
    preview_for: Option<PathBuf>,
    preview: Option<egui::TextureHandle>,
    model_stats: Option<(usize, usize)>,
    options: ConvertOptions,
}

impl ConverterApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        setup_style(&cc.egui_ctx);

        let last_dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));

        // winit only emits file-drop events on X11. On a Wayland session we
        // prefer the X11 (XWayland) backend so dragging from Thunar works.
        // Set HYPR_CONVERTER_NATIVE_WAYLAND=1 to keep native Wayland instead.
        let use_x11 = std::env::var("WINIT_UNIX_BACKEND")
            .map(|v| v.eq_ignore_ascii_case("x11"))
            .unwrap_or(false);
        let wayland_drop_unsupported = std::env::var_os("WAYLAND_DISPLAY").is_some() && !use_x11;

        Self {
            input_file: None,
            kind: Kind::Other,
            output_format: String::new(),
            output_override: None,
            overwrite: false,
            last_dir,
            status: Status::Idle,
            job: None,
            progress: None,
            wayland_drop_unsupported,
            preview_for: None,
            preview: None,
            model_stats: None,
            options: ConvertOptions::default(),
        }
    }

    fn set_input(&mut self, path: PathBuf) {
        if path.is_dir() {
            self.status = Status::Error("That is a folder. Drop a file instead.".into());
            return;
        }
        if !path.is_file() {
            self.status = Status::Error(format!("Not a file: {}", path.display()));
            return;
        }

        let kind = Kind::from_path(&path);
        if kind == Kind::Other {
            self.status = Status::Error(format!(
                "Unsupported file type: {}",
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string())
            ));
        }

        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            self.last_dir = parent.to_path_buf();
        }

        let formats: Vec<&'static str> = target_groups(kind)
            .into_iter()
            .flat_map(|(_, extensions)| extensions)
            .collect();
        let current_ext = extension_of(&path);
        self.output_format = formats
            .iter()
            .find(|f| !f.eq_ignore_ascii_case(&current_ext))
            .or_else(|| formats.first())
            .unwrap_or(&"")
            .to_string();

        self.input_file = Some(path);
        self.kind = kind;
        self.output_override = None;
        self.preview = None;
        self.preview_for = None;
        self.model_stats = None;
        if kind != Kind::Other {
            self.status = Status::Idle;
        }
    }

    fn ensure_preview(&mut self, ctx: &egui::Context) {
        if self.preview_for == self.input_file {
            return;
        }
        self.preview_for = self.input_file.clone();
        self.preview = None;
        self.model_stats = None;

        let Some(path) = self.input_file.clone() else {
            return;
        };
        match self.kind {
            Kind::Image => {
                let Ok(image) = image::open(&path) else {
                    return;
                };
                let thumb = image.thumbnail(480, 480);
                let rgba = thumb.to_rgba8();
                let size = [rgba.width() as usize, rgba.height() as usize];
                let color_image = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                self.preview =
                    Some(ctx.load_texture("preview", color_image, egui::TextureOptions::LINEAR));
            }
            Kind::Model => {
                let Ok(model) = mesh::load(&path) else {
                    return;
                };
                self.model_stats = Some((model.vertex_count(), model.triangle_count()));
                let preview = mesh::preview(&model, 420);
                let size = [preview.width() as usize, preview.height() as usize];
                let color_image = egui::ColorImage::from_rgba_unmultiplied(size, preview.as_raw());
                self.preview = Some(ctx.load_texture(
                    "model-preview",
                    color_image,
                    egui::TextureOptions::LINEAR,
                ));
            }
            _ => {}
        }
    }

    fn output_path(&self) -> Option<PathBuf> {
        let input = self.input_file.as_ref()?;
        if self.output_format.is_empty() {
            return None;
        }

        if let Some(override_path) = &self.output_override {
            let matches = override_path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case(&self.output_format))
                .unwrap_or(false);
            if matches {
                return Some(override_path.clone());
            }
        }

        let dir = input
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let stem = input.file_stem()?.to_string_lossy().into_owned();
        let same_ext = extension_of(input).eq_ignore_ascii_case(&self.output_format);
        let name = if same_ext {
            format!("{stem}_converted.{}", self.output_format)
        } else {
            format!("{stem}.{}", self.output_format)
        };
        Some(dir.join(name))
    }

    fn start_conversion(&mut self, ctx: &egui::Context) {
        if self.job.is_some() {
            return;
        }

        let Some(input) = self.input_file.clone() else {
            self.status = Status::Error("Choose a file first.".into());
            return;
        };
        let Some(output) = self.output_path() else {
            self.status = Status::Error("No output format selected.".into());
            return;
        };
        if output == input {
            self.status = Status::Error("Refusing to overwrite the input file.".into());
            return;
        }
        if output.exists() && !self.overwrite {
            self.status = Status::Error(format!(
                "{} already exists. Enable \"Overwrite\" or pick another name.",
                output.display()
            ));
            return;
        }
        if let Some(parent) = output.parent()
            && !parent.as_os_str().is_empty()
            && !parent.is_dir()
        {
            self.status = Status::Error(format!(
                "Output folder does not exist: {}",
                parent.display()
            ));
            return;
        }

        let (tx, rx) = mpsc::channel();
        self.job = Some(rx);
        self.status = Status::Running;

        let progress = Arc::new(AtomicU32::new(0));
        self.progress = Some(progress.clone());
        let repaint = ctx.clone();
        let options = self.options;
        std::thread::spawn(move || {
            let report = progress.clone();
            let callback = move |value: f32| {
                report.store(
                    (value.clamp(0.0, 1.0) * 1000.0).round() as u32,
                    Ordering::Relaxed,
                );
            };
            let result = convert_file_with_progress(&input, &output, options, &callback)
                .map(|()| output)
                .map_err(|e| format!("{e:#}"));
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
                self.status = Status::Success(format!("Saved {}", path.display()));
            }
            Ok(Err(message)) => {
                self.status = Status::Error(message);
            }
            Err(TryRecvError::Empty) => {
                self.job = Some(rx);
                ctx.request_repaint_after(Duration::from_millis(100));
            }
            Err(TryRecvError::Disconnected) => {
                self.status = Status::Error("Conversion thread stopped unexpectedly.".into());
            }
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if dropped.is_empty() {
            return;
        }

        let extra = dropped.len().saturating_sub(1);
        self.set_input(dropped[0].clone());
        if extra > 0 && self.input_file.is_some() && self.kind != Kind::Other {
            self.status = Status::Info(format!(
                "Loaded the first file; {extra} more were dropped and ignored (one at a time)."
            ));
        }
    }

    fn open_thunar(&mut self) {
        let dir = self
            .input_file
            .as_ref()
            .and_then(|p| p.parent())
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.last_dir.clone());

        // When this app runs through XWayland we also open Thunar as an X11
        // client, because Hyprland's Wayland->XWayland drag-and-drop bridge is
        // unreliable. A private D-Bus session keeps this instance separate from
        // a Thunar that is already running as a native Wayland client.
        let use_x11 = std::env::var("WINIT_UNIX_BACKEND")
            .map(|v| v.eq_ignore_ascii_case("x11"))
            .unwrap_or(false);

        let result = if use_x11 {
            let mut command = Command::new("dbus-run-session");
            command
                .args(["--", "thunar"])
                .env("GDK_BACKEND", "x11")
                .arg(&dir);
            match command.spawn() {
                Ok(child) => Ok(child),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Command::new("thunar")
                    .env("GDK_BACKEND", "x11")
                    .arg(&dir)
                    .spawn(),
                Err(err) => Err(err),
            }
        } else {
            Command::new("thunar").arg(&dir).spawn()
        };

        match result {
            Ok(child) => {
                // Reap the child when Thunar closes so we do not accumulate zombies.
                std::thread::spawn(move || {
                    let mut child = child;
                    let _ = child.wait();
                });
                self.last_dir = dir;
                self.status = Status::Info(if use_x11 {
                    "Thunar is open in X11 mode — drag a file from it into this window.".into()
                } else {
                    "Thunar opened — drag the file into this window.".into()
                });
            }
            Err(err) => match Command::new("xdg-open").arg(&self.last_dir).spawn() {
                Ok(_) => {
                    self.status = Status::Info("File manager opened.".into());
                }
                Err(fallback_err) => {
                    self.status = Status::Error(format!(
                        "Could not open Thunar ({err}); xdg-open also failed ({fallback_err})."
                    ));
                }
            },
        }
    }

    fn browse_for_file(&mut self) {
        let mut dialog = rfd::FileDialog::new().set_directory(&self.last_dir);
        dialog = dialog.add_filter(
            "Media and 3D files",
            &[
                "png", "jpg", "jpeg", "bmp", "gif", "webp", "tiff", "mp3", "wav", "flac", "aac",
                "ogg", "m4a", "wma", "mp4", "mov", "avi", "mkv", "wmv", "webm", "flv", "mpg",
                "mpeg", "glb", "gltf", "obj", "stl", "ply",
            ],
        );
        if let Some(path) = dialog.pick_file() {
            self.set_input(path);
        }
    }

    fn choose_output_path(&mut self) {
        let Some(default_output) = self.output_path() else {
            self.status = Status::Error("Choose an input file first.".into());
            return;
        };

        let file_name = default_output
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "output".into());
        let mut dialog = rfd::FileDialog::new()
            .set_directory(&self.last_dir)
            .set_file_name(&file_name);
        if let Some(ext) = default_output.extension().and_then(|e| e.to_str()) {
            dialog = dialog.add_filter(ext.to_uppercase(), &[ext]);
        }
        if let Some(path) = dialog.save_file() {
            // Make sure the chosen name ends with the selected format; the
            // converter decides the output format from the extension.
            let has_matching_ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case(&self.output_format))
                .unwrap_or(false);
            let path = if has_matching_ext {
                path
            } else {
                path.with_extension(&self.output_format)
            };
            self.output_override = Some(path);
            self.status = Status::Idle;
        }
    }

    fn clear_input(&mut self) {
        self.input_file = None;
        self.kind = Kind::Other;
        self.output_format.clear();
        self.output_override = None;
        self.preview = None;
        self.preview_for = None;
        self.model_stats = None;
        self.status = Status::Idle;
    }

    // -----------------------------------------------------------------------
    // UI
    // -----------------------------------------------------------------------

    fn ui_root(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let available = ui.available_width();
        let horizontal_pad = 28.0;
        let content_width = (available - horizontal_pad * 2.0)
            .clamp(320.0, 940.0)
            .min(available);
        let side_padding = ((available - content_width) * 0.5).max(0.0);

        ui.horizontal_top(|ui| {
            ui.add_space(side_padding);
            ui.vertical(|ui| {
                ui.set_width(content_width);
                ui.add_space(28.0);
                self.ui_header(ui);
                ui.add_space(20.0);
                self.ui_drop_zone(ui, ctx);
                ui.add_space(14.0);
                self.ui_toolbar(ui);
                ui.add_space(16.0);

                if self.input_file.is_some() {
                    self.ui_file_card(ui);
                    ui.add_space(14.0);
                }

                if self.input_file.is_some() && self.kind != Kind::Other {
                    self.ui_output_card(ui, ctx);
                    ui.add_space(14.0);
                }

                if !matches!(self.status, Status::Idle) {
                    self.ui_status(ui);
                    ui.add_space(14.0);
                }

                if self.input_file.is_none() {
                    self.ui_empty_help(ui);
                    ui.add_space(14.0);
                }

                self.ui_footer(ui);
                ui.add_space(24.0);
            });
        });
    }

    fn ui_header(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            draw_logo(ui);
            ui.add_space(4.0);
            ui.vertical(|ui| {
                ui.label(
                    egui::RichText::new("Hyprland Converter")
                        .size(26.0)
                        .strong()
                        .color(TEXT),
                );
                ui.label(
                    egui::RichText::new("Images, audio, video and 3D models. Zero fuss.")
                        .size(13.0)
                        .color(MUTED),
                );
            });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (color, label) = if self.wayland_drop_unsupported {
                    (WARN, "Native Wayland · use the picker")
                } else {
                    (SUCCESS, "Drag & drop ready")
                };
                egui::Frame::none()
                    .fill(color.gamma_multiply(0.12))
                    .stroke(egui::Stroke::new(1.0_f32, color.gamma_multiply(0.35)))
                    .rounding(egui::Rounding::same(20.0))
                    .inner_margin(egui::Margin::symmetric(12.0, 7.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (rect, _) =
                                ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                            ui.painter().circle_filled(rect.center(), 4.0, color);
                            ui.label(egui::RichText::new(label).size(11.5).strong().color(color));
                        });
                    });
            });
        });
    }

    fn ui_drop_zone(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let hovered_names: Vec<String> = ctx.input(|i| {
            i.raw
                .hovered_files
                .iter()
                .filter_map(|f| f.path.as_ref().map(|p| file_name(p)))
                .collect()
        });
        let hovering = !hovered_names.is_empty();

        let fill = if hovering {
            ACCENT.gamma_multiply(0.16)
        } else {
            CARD
        };
        let stroke_color = if hovering { ACCENT } else { BORDER };
        let stroke_width = if hovering { 2.0_f32 } else { 1.0_f32 };

        let frame = egui::Frame::none()
            .fill(fill)
            .stroke(egui::Stroke::new(stroke_width, stroke_color))
            .rounding(egui::Rounding::same(18.0))
            .inner_margin(egui::Margin::symmetric(26.0, 24.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(64.0, 64.0), egui::Sense::hover());
                    ui.painter().circle_filled(
                        rect.center(),
                        32.0,
                        ACCENT.gamma_multiply(if hovering { 0.34 } else { 0.18 }),
                    );
                    draw_drop_icon(ui.painter(), rect, ACCENT);

                    ui.add_space(10.0);
                    if hovering {
                        ui.label(
                            egui::RichText::new("Release to load")
                                .size(21.0)
                                .strong()
                                .color(TEXT),
                        );
                        ui.label(
                            egui::RichText::new(hovered_names.join(", "))
                                .size(12.5)
                                .color(MUTED),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new("Drop a media file here")
                                .size(21.0)
                                .strong()
                                .color(TEXT),
                        );
                        ui.label(
                            egui::RichText::new(
                                "Images, audio, video and 3D models · click anywhere in this area to browse",
                            )
                            .size(12.5)
                            .color(MUTED),
                        );
                    }
                });
            });

        let response = ui.interact(
            frame.response.rect,
            ui.id().with("drop_zone"),
            egui::Sense::click(),
        );
        if response.hovered() {
            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if response.clicked() {
            self.browse_for_file();
        }
        if hovering {
            ctx.request_repaint();
        }
    }

    fn ui_toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if secondary_button(ui, "Open Thunar").clicked() {
                self.open_thunar();
            }
            if accent_button(ui, "Choose file").clicked() {
                self.browse_for_file();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                keyboard_hint(ui, "Ctrl+O");
            });
        });
    }

    fn ui_file_card(&mut self, ui: &mut egui::Ui) {
        let Some(input) = self.input_file.clone() else {
            return;
        };

        card(ui, |ui| {
            ui.horizontal(|ui| {
                let (thumb_rect, _) =
                    ui.allocate_exact_size(egui::vec2(120.0, 120.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(thumb_rect, egui::Rounding::same(14.0), BG_TOP);
                if let Some(texture) = &self.preview {
                    let tex_size = texture.size_vec2();
                    let scale =
                        (thumb_rect.width() / tex_size.x).min(thumb_rect.height() / tex_size.y);
                    let fit_rect =
                        egui::Rect::from_center_size(thumb_rect.center(), tex_size * scale);
                    ui.put(
                        fit_rect,
                        egui::Image::new((texture.id(), tex_size))
                            .fit_to_exact_size(fit_rect.size())
                            .rounding(12.0),
                    );
                } else {
                    draw_kind_icon(ui.painter(), thumb_rect, self.kind);
                }
                ui.painter().rect_stroke(
                    thumb_rect,
                    egui::Rounding::same(14.0),
                    egui::Stroke::new(1.0_f32, BORDER),
                );

                ui.add_space(16.0);
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new(file_name(&input))
                            .size(19.0)
                            .strong()
                            .color(TEXT),
                    );
                    let parent = input
                        .parent()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default();
                    ui.label(
                        egui::RichText::new(shorten_path(&parent, 64))
                            .size(12.0)
                            .color(MUTED),
                    );
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        let kind_color = if self.kind == Kind::Model {
                            MODEL_ACCENT
                        } else {
                            ACCENT
                        };
                        chip(ui, self.kind.label(), kind_color);
                        let size = std::fs::metadata(&input)
                            .map(|m| human_size(m.len()))
                            .unwrap_or_else(|_| "unknown".into());
                        chip(ui, &size, MUTED);
                        if let Some((vertices, triangles)) = self.model_stats {
                            chip(
                                ui,
                                &format!("{} tris", human_count(triangles)),
                                MODEL_ACCENT,
                            );
                            chip(ui, &format!("{} verts", human_count(vertices)), MUTED);
                        }
                        let ext = extension_of(&input).to_uppercase();
                        if !ext.is_empty() {
                            chip(
                                ui,
                                &ext,
                                if self.kind == Kind::Model {
                                    MODEL_ACCENT
                                } else {
                                    SUCCESS
                                },
                            );
                        }
                    });
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ghost_button(ui, "Clear").clicked() {
                        self.clear_input();
                    }
                });
            });
        });
    }

    fn ui_output_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        card(ui, |ui| {
            section_title(ui, "Output format", "pick a target");
            ui.add_space(10.0);

            let groups = target_groups(self.kind);
            let show_group_titles = groups.len() > 1;
            for (index, (title, extensions)) in groups.iter().enumerate() {
                if show_group_titles {
                    if index > 0 {
                        ui.add_space(10.0);
                    }
                    ui.label(egui::RichText::new(*title).size(10.5).strong().color(FAINT));
                    ui.add_space(2.0);
                }
                ui.horizontal_wrapped(|ui| {
                    for format in extensions {
                        let selected = self.output_format.eq_ignore_ascii_case(format);
                        if format_pill(ui, &format.to_uppercase(), selected, target_color(title))
                            .clicked()
                        {
                            self.output_format = (*format).to_string();
                            self.output_override = None;
                        }
                    }
                });
            }

            if self.kind == Kind::Video && self.output_format.eq_ignore_ascii_case("gif") {
                ui.add_space(12.0);
                self.ui_gif_options(ui);
            } else if self.kind == Kind::Video
                && AUDIO_FORMATS
                    .iter()
                    .any(|f| self.output_format.eq_ignore_ascii_case(f))
            {
                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new(
                        "Only the audio track is extracted; the video stream is dropped.",
                    )
                    .size(11.5)
                    .color(SUCCESS),
                );
            } else if self.kind == Kind::Model {
                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new("Geometry only — materials and textures are not exported.")
                        .size(11.5)
                        .color(MUTED),
                );
            }

            ui.add_space(14.0);
            ui.separator();
            ui.add_space(12.0);

            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Destination")
                        .size(12.0)
                        .strong()
                        .color(MUTED),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ghost_button(ui, "Change").clicked() {
                        self.choose_output_path();
                    }
                    if let Some(output) = self.output_path() {
                        ui.label(
                            egui::RichText::new(shorten_path(&output.display().to_string(), 72))
                                .monospace()
                                .size(11.5)
                                .color(TEXT),
                        );
                    }
                });
            });

            ui.add_space(16.0);

            ui.horizontal(|ui| {
                ui.checkbox(
                    &mut self.overwrite,
                    egui::RichText::new("Overwrite existing")
                        .size(12.0)
                        .color(MUTED),
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let running = self.job.is_some();
                    if running {
                        ui.add(egui::Spinner::new().size(18.0).color(ACCENT));
                        ui.add_space(2.0);
                        ui.label(egui::RichText::new("Converting…").size(12.5).color(MUTED));
                    }
                    let label = if running { "Working" } else { "Convert now" };
                    let button = egui::Button::new(
                        egui::RichText::new(label)
                            .size(15.0)
                            .strong()
                            .color(egui::Color32::WHITE),
                    )
                    .fill(if running {
                        ACCENT.gamma_multiply(0.55)
                    } else {
                        ACCENT
                    })
                    .stroke(egui::Stroke::NONE)
                    .rounding(egui::Rounding::same(11.0))
                    .min_size(egui::vec2(168.0, 42.0));
                    if ui.add_enabled(!running, button).clicked() {
                        self.start_conversion(ctx);
                    }
                    keyboard_hint(ui, "Ctrl+Enter");
                });
            });
        });
    }

    fn ui_gif_options(&mut self, ui: &mut egui::Ui) {
        egui::Frame::none()
            .fill(CARD_ALT)
            .stroke(egui::Stroke::new(1.0_f32, WARN.gamma_multiply(0.30)))
            .rounding(egui::Rounding::same(10.0))
            .inner_margin(egui::Margin::symmetric(14.0, 12.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new("GIF clip")
                            .size(12.0)
                            .strong()
                            .color(WARN),
                    );
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new("Length").size(11.0).color(MUTED));
                    ui.add(
                        egui::DragValue::new(&mut self.options.gif_seconds)
                            .clamp_range(1..=300)
                            .suffix(" s"),
                    );
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new("FPS").size(11.0).color(MUTED));
                    ui.add(egui::DragValue::new(&mut self.options.gif_fps).clamp_range(1..=60));
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new("Width").size(11.0).color(MUTED));
                    ui.add(
                        egui::DragValue::new(&mut self.options.gif_width)
                            .clamp_range(80..=1920)
                            .suffix(" px"),
                    );
                });
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(format!(
                        "Only the first {} seconds of the video are captured.",
                        self.options.gif_seconds
                    ))
                    .size(11.0)
                    .color(MUTED),
                );
            });
    }

    fn ui_status(&self, ui: &mut egui::Ui) {
        let (color, text) = match &self.status {
            Status::Idle => return,
            Status::Info(message) => (ACCENT, message.as_str()),
            Status::Running => (ACCENT, "Converting…"),
            Status::Success(message) => (SUCCESS, message.as_str()),
            Status::Error(message) => (ERROR, message.as_str()),
        };
        let running = matches!(self.status, Status::Running);
        let fraction = self
            .progress
            .as_ref()
            .map(|progress| progress.load(Ordering::Relaxed) as f32 / 1000.0)
            .unwrap_or(0.0);

        egui::Frame::none()
            .fill(color.gamma_multiply(0.10))
            .stroke(egui::Stroke::new(1.0_f32, color.gamma_multiply(0.34)))
            .rounding(egui::Rounding::same(12.0))
            .inner_margin(egui::Margin::symmetric(15.0, 12.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    if running {
                        ui.add(egui::Spinner::new().size(15.0).color(color));
                    } else {
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                        ui.painter().circle_filled(rect.center(), 4.0, color);
                    }
                    ui.label(egui::RichText::new(text).size(12.5).color(color));
                    if running && fraction > 0.0 {
                        ui.label(
                            egui::RichText::new(format!("{:>3.0}%", fraction * 100.0))
                                .size(11.5)
                                .color(FAINT),
                        );
                    }
                });
                if running && fraction > 0.0 {
                    ui.add_space(7.0);
                    let (rect, _) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), 6.0),
                        egui::Sense::hover(),
                    );
                    let radius = egui::Rounding::same(3.0);
                    ui.painter().rect_filled(rect, radius, BORDER);
                    let fill = egui::Rect::from_min_size(
                        rect.min,
                        egui::vec2(rect.width() * fraction, rect.height()),
                    );
                    ui.painter().rect_filled(fill, radius, color);
                }
            });
    }

    fn ui_empty_help(&self, ui: &mut egui::Ui) {
        ui.columns(3, |columns| {
            for (index, (title, body)) in [
                (
                    "Drop or browse",
                    "Drag a file in, click the drop zone, or use Ctrl+O.",
                ),
                (
                    "Pick a format",
                    "Only compatible image, audio and video formats are offered.",
                ),
                (
                    "Convert",
                    "Conversion runs in the background. Ffmpeg handles audio and video.",
                ),
            ]
            .iter()
            .enumerate()
            {
                card(&mut columns[index], |ui| {
                    ui.set_min_height(94.0);
                    ui.horizontal(|ui| {
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(28.0, 28.0), egui::Sense::hover());
                        ui.painter().circle_filled(
                            rect.center(),
                            14.0,
                            ACCENT.gamma_multiply(0.18),
                        );
                        ui.painter().text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            (index + 1).to_string(),
                            egui::FontId::proportional(14.0),
                            ACCENT,
                        );
                        ui.label(egui::RichText::new(*title).size(14.0).strong().color(TEXT));
                    });
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(*body).size(12.0).color(MUTED));
                });
            }
        });
    }

    fn ui_footer(&self, ui: &mut egui::Ui) {
        ui.add_space(2.0);
        ui.vertical_centered(|ui| {
            ui.label(
                egui::RichText::new(
                    "Made for Hyprland · images with the image crate · audio/video with ffmpeg · 3D with pure Rust",
                )
                .size(11.0)
                .color(FAINT),
            );
        });
    }
}

impl eframe::App for ConverterApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_job(ctx);
        self.handle_dropped_files(ctx);
        self.ensure_preview(ctx);

        if ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::O)) {
            self.browse_for_file();
        }
        if ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::Enter)) {
            self.start_conversion(ctx);
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(BG_TOP))
            .show(ctx, |ui| {
                paint_background(ui);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.ui_root(ui, ctx));
            });
    }
}

// ---------------------------------------------------------------------------
// Shared UI helpers
// ---------------------------------------------------------------------------

fn setup_style(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    let visuals = &mut style.visuals;
    visuals.dark_mode = true;
    visuals.override_text_color = Some(TEXT);
    visuals.panel_fill = BG_TOP;
    visuals.window_fill = CARD;
    visuals.extreme_bg_color = BG_TOP;
    visuals.faint_bg_color = CARD_ALT;
    visuals.hyperlink_color = ACCENT;
    visuals.selection.bg_fill = ACCENT_SOFT;
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, ACCENT);
    visuals.window_rounding = egui::Rounding::same(14.0);
    visuals.menu_rounding = egui::Rounding::same(10.0);

    visuals.widgets.noninteractive.bg_fill = CARD;
    visuals.widgets.noninteractive.weak_bg_fill = CARD;
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, BORDER);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, MUTED);

    visuals.widgets.inactive.bg_fill = CARD_ALT;
    visuals.widgets.inactive.weak_bg_fill = CARD_ALT;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, BORDER);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, TEXT);

    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(36, 46, 66);
    visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(36, 46, 66);
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);

    visuals.widgets.active.bg_fill = ACCENT;
    visuals.widgets.active.weak_bg_fill = ACCENT;
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);

    visuals.widgets.open.bg_fill = CARD_ALT;
    visuals.widgets.open.weak_bg_fill = CARD_ALT;
    visuals.widgets.open.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT);
    visuals.widgets.open.fg_stroke = egui::Stroke::new(1.0_f32, TEXT);

    for widget in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        widget.rounding = egui::Rounding::same(9.0);
    }

    style.spacing.item_spacing = egui::vec2(10.0, 8.0);
    style.spacing.button_padding = egui::vec2(14.0, 8.0);
    style.spacing.interact_size.y = 34.0;
    style.spacing.scroll = egui::style::ScrollStyle::solid();

    ctx.set_style(style);
}

fn paint_background(ui: &egui::Ui) {
    let rect = ui.max_rect();
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), BG_TOP);
    mesh.colored_vertex(rect.right_top(), BG_TOP);
    mesh.colored_vertex(rect.left_bottom(), BG_BOTTOM);
    mesh.colored_vertex(rect.right_bottom(), BG_BOTTOM);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(2, 1, 3);
    ui.painter().add(egui::Shape::mesh(mesh));

    let blue_glow = egui::Color32::from_rgba_unmultiplied(110, 139, 255, 20);
    ui.painter().circle_filled(
        egui::pos2(rect.right() - 60.0, rect.top() + 30.0),
        230.0,
        blue_glow,
    );
    let violet_glow = egui::Color32::from_rgba_unmultiplied(124, 92, 255, 14);
    ui.painter().circle_filled(
        egui::pos2(rect.left() + 40.0, rect.bottom() - 20.0),
        200.0,
        violet_glow,
    );
}

fn card(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::none()
        .fill(CARD)
        .stroke(egui::Stroke::new(1.0_f32, BORDER))
        .rounding(egui::Rounding::same(16.0))
        .inner_margin(egui::Margin::same(18.0))
        .shadow(egui::epaint::Shadow {
            extrusion: 10.0,
            color: egui::Color32::from_black_alpha(55),
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui);
        });
}

fn section_title(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(3.0, 16.0), egui::Sense::hover());
        ui.painter()
            .rect_filled(rect, egui::Rounding::same(2.0), ACCENT);
        ui.label(egui::RichText::new(title).size(15.0).strong().color(TEXT));
        ui.label(egui::RichText::new(subtitle).size(11.5).color(FAINT));
    });
}

fn chip(ui: &mut egui::Ui, text: &str, color: egui::Color32) {
    egui::Frame::none()
        .fill(color.gamma_multiply(0.12))
        .stroke(egui::Stroke::new(1.0_f32, color.gamma_multiply(0.30)))
        .rounding(egui::Rounding::same(6.0))
        .inner_margin(egui::Margin::symmetric(8.0, 3.0))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(10.5).strong().color(color));
        });
}

fn accent_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(
            egui::RichText::new(text)
                .size(14.0)
                .strong()
                .color(egui::Color32::WHITE),
        )
        .fill(ACCENT)
        .stroke(egui::Stroke::NONE)
        .rounding(egui::Rounding::same(10.0))
        .min_size(egui::vec2(132.0, 38.0)),
    )
}

fn secondary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(egui::RichText::new(text).size(14.0).strong().color(ACCENT))
            .fill(ACCENT_SOFT)
            .stroke(egui::Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.45)))
            .rounding(egui::Rounding::same(10.0))
            .min_size(egui::vec2(132.0, 38.0)),
    )
}

fn ghost_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(egui::RichText::new(text).size(12.0).color(MUTED))
            .fill(egui::Color32::TRANSPARENT)
            .stroke(egui::Stroke::new(1.0_f32, BORDER))
            .rounding(egui::Rounding::same(8.0))
            .min_size(egui::vec2(0.0, 28.0)),
    )
}

fn format_pill(
    ui: &mut egui::Ui,
    text: &str,
    selected: bool,
    color: egui::Color32,
) -> egui::Response {
    let text_color = if selected {
        egui::Color32::WHITE
    } else {
        color.gamma_multiply(0.95)
    };
    ui.add(
        egui::Button::new(
            egui::RichText::new(text)
                .size(11.5)
                .strong()
                .color(text_color),
        )
        .fill(if selected { color } else { CARD_ALT })
        .stroke(egui::Stroke::new(
            1.0_f32,
            if selected {
                color
            } else {
                color.gamma_multiply(0.35)
            },
        ))
        .rounding(egui::Rounding::same(8.0))
        .min_size(egui::vec2(0.0, 30.0)),
    )
}

fn keyboard_hint(ui: &mut egui::Ui, keys: &str) {
    ui.label(
        egui::RichText::new(keys)
            .monospace()
            .size(10.5)
            .color(FAINT),
    );
}

fn draw_logo(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(52.0, 52.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, egui::Rounding::same(15.0), ACCENT);
    painter.rect_stroke(
        rect.shrink(0.5),
        egui::Rounding::same(15.0),
        egui::Stroke::new(
            1.0_f32,
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 45),
        ),
    );

    let white = egui::Color32::WHITE;
    let c = rect.center();
    // Top arrow pointing right.
    painter.line_segment(
        [
            egui::pos2(c.x - 10.0, c.y - 5.0),
            egui::pos2(c.x + 7.0, c.y - 5.0),
        ],
        egui::Stroke::new(2.2_f32, white),
    );
    painter.add(egui::Shape::convex_polygon(
        vec![
            egui::pos2(c.x + 7.0, c.y - 9.0),
            egui::pos2(c.x + 13.0, c.y - 5.0),
            egui::pos2(c.x + 7.0, c.y - 1.0),
        ],
        white,
        egui::Stroke::NONE,
    ));
    // Bottom arrow pointing left.
    painter.line_segment(
        [
            egui::pos2(c.x + 10.0, c.y + 5.0),
            egui::pos2(c.x - 7.0, c.y + 5.0),
        ],
        egui::Stroke::new(2.2_f32, white),
    );
    painter.add(egui::Shape::convex_polygon(
        vec![
            egui::pos2(c.x - 7.0, c.y + 1.0),
            egui::pos2(c.x - 13.0, c.y + 5.0),
            egui::pos2(c.x - 7.0, c.y + 9.0),
        ],
        white,
        egui::Stroke::NONE,
    ));
}

fn draw_drop_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let c = rect.center();
    let stroke = egui::Stroke::new(2.4_f32, color);
    painter.line_segment(
        [egui::pos2(c.x, c.y - 15.0), egui::pos2(c.x, c.y + 7.0)],
        stroke,
    );
    painter.line_segment(
        [egui::pos2(c.x - 7.0, c.y), egui::pos2(c.x, c.y + 7.0)],
        stroke,
    );
    painter.line_segment(
        [egui::pos2(c.x + 7.0, c.y), egui::pos2(c.x, c.y + 7.0)],
        stroke,
    );
    painter.line_segment(
        [
            egui::pos2(c.x - 12.0, c.y + 15.0),
            egui::pos2(c.x + 12.0, c.y + 15.0),
        ],
        egui::Stroke::new(2.4_f32, color),
    );
}

fn draw_kind_icon(painter: &egui::Painter, rect: egui::Rect, kind: Kind) {
    let icon = egui::Rect::from_center_size(rect.center(), egui::vec2(46.0, 46.0));
    let color = ACCENT;
    match kind {
        Kind::Image => {
            painter.rect_stroke(
                icon,
                egui::Rounding::same(6.0),
                egui::Stroke::new(2.0_f32, color),
            );
            painter.circle_filled(
                egui::pos2(icon.left() + 12.0, icon.top() + 12.0),
                4.0,
                color,
            );
            painter.add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(icon.left() + 5.0, icon.bottom() - 6.0),
                    egui::pos2(icon.left() + 19.0, icon.bottom() - 21.0),
                    egui::pos2(icon.left() + 30.0, icon.bottom() - 10.0),
                    egui::pos2(icon.right() - 5.0, icon.bottom() - 18.0),
                    egui::pos2(icon.right() - 5.0, icon.bottom() - 6.0),
                ],
                color,
                egui::Stroke::NONE,
            ));
        }
        Kind::Audio => {
            let stem_x = icon.right() - 12.0;
            painter.line_segment(
                [
                    egui::pos2(stem_x, icon.top() + 10.0),
                    egui::pos2(stem_x, icon.bottom() - 13.0),
                ],
                egui::Stroke::new(2.5_f32, color),
            );
            painter.line_segment(
                [
                    egui::pos2(stem_x - 11.0, icon.top() + 13.0),
                    egui::pos2(stem_x - 11.0, icon.bottom() - 10.0),
                ],
                egui::Stroke::new(2.5_f32, color),
            );
            painter.line_segment(
                [
                    egui::pos2(stem_x - 11.0, icon.top() + 13.0),
                    egui::pos2(stem_x, icon.top() + 10.0),
                ],
                egui::Stroke::new(2.5_f32, color),
            );
            painter.circle_filled(egui::pos2(stem_x - 16.0, icon.bottom() - 10.0), 5.5, color);
        }
        Kind::Video => {
            painter.add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(icon.left() + 13.0, icon.top() + 5.0),
                    egui::pos2(icon.left() + 13.0, icon.bottom() - 5.0),
                    egui::pos2(icon.right() - 6.0, icon.center().y),
                ],
                color,
                egui::Stroke::NONE,
            ));
        }
        Kind::Model => {
            let color = MODEL_ACCENT;
            let stroke = egui::Stroke::new(2.0_f32, color);
            let top = egui::pos2(icon.center().x, icon.top() + 6.0);
            let left = egui::pos2(icon.left() + 6.0, icon.top() + 17.0);
            let right = egui::pos2(icon.right() - 6.0, icon.top() + 17.0);
            let mid = egui::pos2(icon.center().x, icon.top() + 27.0);
            let bottom_left = egui::pos2(icon.left() + 6.0, icon.bottom() - 6.0);
            let bottom_right = egui::pos2(icon.right() - 6.0, icon.bottom() - 6.0);
            let bottom_mid = egui::pos2(icon.center().x, icon.bottom() - 16.0);
            for (a, b) in [
                (top, left),
                (top, right),
                (left, mid),
                (right, mid),
                (left, bottom_left),
                (right, bottom_right),
                (mid, bottom_mid),
                (bottom_left, bottom_mid),
                (bottom_right, bottom_mid),
            ] {
                painter.line_segment([a, b], stroke);
            }
        }
        Kind::Other => {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "?",
                egui::FontId::proportional(42.0),
                color,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Paths / formatting
// ---------------------------------------------------------------------------

/// Target formats grouped by purpose, so the output card can show a short
/// heading for each group. Every listed extension is a valid output format.
pub(crate) fn target_groups(kind: Kind) -> Vec<(&'static str, Vec<&'static str>)> {
    match kind {
        Kind::Image => vec![
            (
                "Image",
                IMAGE_FORMATS
                    .iter()
                    .copied()
                    .filter(|ext| *ext != "gif")
                    .collect(),
            ),
            // GIF encoding for photos writes a single frame. This also lets an
            // animated GIF input be flattened to its first frame.
            ("Single-frame GIF", vec!["gif"]),
        ],
        Kind::Audio => vec![("Audio", AUDIO_FORMATS.to_vec())],
        Kind::Video => vec![
            ("Video", VIDEO_FORMATS.to_vec()),
            ("Animated image", vec!["gif"]),
            ("Extract audio", AUDIO_FORMATS.to_vec()),
        ],
        Kind::Model => vec![("3D model", MODEL_FORMATS.to_vec())],
        Kind::Other => Vec::new(),
    }
}

pub(crate) fn target_color(group: &str) -> egui::Color32 {
    match group {
        "Audio" | "Extract audio" => SUCCESS,
        "Animated image" | "Single-frame GIF" => WARN,
        "3D model" => MODEL_ACCENT,
        _ => ACCENT,
    }
}

fn human_count(value: usize) -> String {
    if value >= 1_000_000 {
        format!("{:.1}M", value as f64 / 1_000_000.0)
    } else if value >= 1_000 {
        format!("{:.1}k", value as f64 / 1_000.0)
    } else {
        value.to_string()
    }
}

pub(crate) fn extension_of(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase()
}

pub(crate) fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

pub(crate) fn human_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn shorten_path(path: &str, max_chars: usize) -> String {
    let chars: Vec<char> = path.chars().collect();
    if chars.len() <= max_chars || max_chars < 8 {
        return path.to_string();
    }
    let keep = max_chars / 2 - 1;
    let head: String = chars[..keep].iter().collect();
    let tail: String = chars[chars.len() - keep..].iter().collect();
    format!("{head}…{tail}")
}

// ---------------------------------------------------------------------------
// Conversion
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) fn convert_file(input: &Path, output: &Path, options: ConvertOptions) -> Result<()> {
    convert_file_with_progress(input, output, options, &|_| {})
}

/// Like [`convert_file`], but reports a 0.0–1.0 progress fraction while
/// ffmpeg-based conversions run. Image and 3D model conversions are fast and
/// report no intermediate progress.
pub(crate) fn convert_file_with_progress(
    input: &Path,
    output: &Path,
    options: ConvertOptions,
    progress: &(dyn Fn(f32) + Sync),
) -> Result<()> {
    let source_kind = Kind::from_path(input);
    let target = extension_of(output);
    if target.is_empty() {
        bail!("Output path has no extension");
    }

    match source_kind {
        Kind::Image => convert_image(input, output, &target),
        Kind::Model => convert_model(input, output, &target),
        Kind::Video if target == "gif" => convert_video_to_gif(input, output, options, progress),
        Kind::Video if AUDIO_FORMATS.contains(&target.as_str()) => {
            convert_audio_from_video(input, output, progress)
        }
        // Audio/video (and any format the dedicated path does not handle).
        Kind::Audio | Kind::Video | Kind::Other => convert_with_ffmpeg(input, output, progress),
    }
}

fn convert_model(input: &Path, output: &Path, target: &str) -> Result<()> {
    let mut model = mesh::load(input)
        .with_context(|| format!("Could not read 3D model {}", input.display()))?;
    mesh::write(&mut model, output, target)
        .with_context(|| format!("Could not write 3D model {}", output.display()))
}

fn convert_image(input: &Path, output: &Path, target: &str) -> Result<()> {
    let format = match target {
        "png" => ImageFormat::Png,
        "jpg" | "jpeg" => ImageFormat::Jpeg,
        "bmp" => ImageFormat::Bmp,
        "gif" => ImageFormat::Gif,
        "webp" => ImageFormat::WebP,
        "tiff" | "tif" => ImageFormat::Tiff,
        other => bail!("Unsupported image output format: {other}"),
    };

    let image =
        image::open(input).with_context(|| format!("Could not read image {}", input.display()))?;

    // JPEG has no alpha channel; convert so transparent images do not fail.
    let image = if matches!(format, ImageFormat::Jpeg) {
        DynamicImage::ImageRgb8(image.to_rgb8())
    } else {
        image
    };

    let file = std::fs::File::create(output)
        .with_context(|| format!("Could not create {}", output.display()))?;
    let mut writer = std::io::BufWriter::new(file);
    image
        .write_to(&mut writer, format)
        .with_context(|| format!("Could not write {}", output.display()))?;
    Ok(())
}

fn convert_with_ffmpeg(input: &Path, output: &Path, progress: &(dyn Fn(f32) + Sync)) -> Result<()> {
    let expected = media_duration(input);
    run_ffmpeg(
        Command::new("ffmpeg")
            .args(["-y", "-hide_banner", "-loglevel", "error"])
            .args(["-progress", "pipe:1", "-nostats"])
            .arg("-i")
            .arg(input)
            .arg(output),
        expected,
        progress,
    )
}

/// Saves the first `options.gif_seconds` of a video as a looping GIF using
/// ffmpeg's palette pipeline (far better colours than a plain GIF encode).
fn convert_video_to_gif(
    input: &Path,
    output: &Path,
    options: ConvertOptions,
    progress: &(dyn Fn(f32) + Sync),
) -> Result<()> {
    let fps = options.gif_fps.max(1);
    let width = options.gif_width.max(2);
    let seconds = options.gif_seconds.max(1);
    let filter = format!(
        "fps={fps},scale={width}:-1:flags=lanczos,split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=bayer:bayer_scale=3"
    );
    run_ffmpeg(
        Command::new("ffmpeg")
            .args(["-y", "-hide_banner", "-loglevel", "error"])
            .args(["-progress", "pipe:1", "-nostats"])
            .arg("-t")
            .arg(seconds.to_string())
            .arg("-i")
            .arg(input)
            .args(["-vf", &filter, "-loop", "0"])
            .arg(output),
        Some(seconds as f64),
        progress,
    )
}

/// Extracts the first audio stream from a video, dropping the video stream.
fn convert_audio_from_video(
    input: &Path,
    output: &Path,
    progress: &(dyn Fn(f32) + Sync),
) -> Result<()> {
    let expected = media_duration(input);
    run_ffmpeg(
        Command::new("ffmpeg")
            .args(["-y", "-hide_banner", "-loglevel", "error"])
            .args(["-progress", "pipe:1", "-nostats"])
            .arg("-i")
            .arg(input)
            .args(["-vn", "-map", "0:a:0"])
            .arg(output),
        expected,
        progress,
    )
}

/// Total media duration in seconds, used to turn ffmpeg's `out_time` into a
/// progress fraction. `None` when ffprobe is unavailable or cannot read it.
fn media_duration(input: &Path) -> Option<f64> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(input)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

/// ffmpeg writes progress as `key=value` lines. `out_time_ms` is historically
/// microseconds despite its name; both keys are divided by one million.
fn parse_ffmpeg_progress(line: &str) -> Option<f64> {
    let (key, value) = line.split_once('=')?;
    if key != "out_time_ms" && key != "out_time_us" {
        return None;
    }
    value
        .trim()
        .parse::<f64>()
        .ok()
        .map(|value| value / 1_000_000.0)
}

fn run_ffmpeg(
    command: &mut Command,
    expected_seconds: Option<f64>,
    progress: &(dyn Fn(f32) + Sync),
) -> Result<()> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            bail!("ffmpeg is not installed. Install it to convert audio and video files.")
        }
        Err(err) => return Err(err).with_context(|| "Could not run ffmpeg"),
    };

    let stderr = child.stderr.take();
    let stderr_thread = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(stderr) = stderr {
            let _ = BufReader::new(stderr).read_to_string(&mut text);
        }
        text
    });

    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines().map_while(|line| line.ok()) {
            let Some(done) = parse_ffmpeg_progress(&line) else {
                continue;
            };
            if let Some(total) = expected_seconds.filter(|total| *total > 0.0) {
                // Keep a hair below 100% until the process really exits.
                progress((done / total).clamp(0.0, 0.98) as f32);
            }
        }
    }

    let status = child.wait().with_context(|| "Could not wait for ffmpeg")?;
    let stderr = stderr_thread.join().unwrap_or_default();
    if status.success() {
        progress(1.0);
        return Ok(());
    }
    let detail = stderr.lines().rev().find(|line| !line.trim().is_empty());
    match detail {
        Some(detail) => bail!("ffmpeg failed: {}", detail.trim()),
        None => bail!("ffmpeg failed with exit status {status}"),
    }
}

// ---------------------------------------------------------------------------
// Startup
// ---------------------------------------------------------------------------

/// Returns true when the X11 backend was forced.
///
/// winit only implements file drag-and-drop on X11, so on a Hyprland/Wayland
/// session we route the window through XWayland (which Hyprland provides by
/// default). Without this, files dropped from Thunar are silently ignored.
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

fn window_icon() -> Option<egui::IconData> {
    let bytes = include_bytes!("../assets/hyprland-converter.png");
    let image = image::load_from_memory(bytes).ok()?.to_rgba8();
    Some(egui::IconData {
        rgba: image.as_raw().clone(),
        width: image.width(),
        height: image.height(),
    })
}

pub(crate) fn run_app(initial: Option<PathBuf>) -> eframe::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Hyprland Converter")
        .with_inner_size([960.0, 780.0])
        .with_min_inner_size([620.0, 460.0])
        .with_app_id("hyprland-converter");
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(icon);
    }

    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Hyprland Converter",
        native_options,
        Box::new(move |cc| {
            let mut app = ConverterApp::new(cc);
            if let Some(path) = initial {
                app.set_input(path);
            }
            Box::new(app) as Box<dyn eframe::App>
        }),
    )
}

#[derive(Clone)]
enum Mode {
    /// Normal GUI, optionally with a file passed on the command line.
    Gui(Option<PathBuf>),
    /// Radial format wheel for one file.
    Wheel(Option<PathBuf>),
    /// Hyprland hotkey entry point: capture the selection, then open the wheel.
    Trigger,
    /// Hyprland hotkey entry point: open the YouTube link downloader wheel.
    Links,
    /// Background process started at login.
    Daemon,
    Help,
}

fn parse_mode() -> Mode {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    match args.first().and_then(|arg| arg.to_str()) {
        Some("--wheel") => Mode::Wheel(args.get(1).map(PathBuf::from)),
        Some("--trigger") => Mode::Trigger,
        Some("--links") => Mode::Links,
        Some("--daemon") => Mode::Daemon,
        Some("--help") | Some("-h") => Mode::Help,
        _ => Mode::Gui(
            args.into_iter()
                .map(PathBuf::from)
                .find(|path| path.is_file()),
        ),
    }
}

fn print_help() {
    println!(
        "Hyprland Converter\n\nUsage:\n  hyprland-converter [FILE]          Open the full converter GUI\n  hyprland-converter --wheel [FILE]  Open the radial format wheel\n  hyprland-converter --trigger       Capture the selected file and open the wheel\n  hyprland-converter --links         Open the YouTube link downloader wheel\n  hyprland-converter --daemon        Stay in the background (for autostart)"
    );
}

fn run_mode(mode: Mode) -> eframe::Result<()> {
    match mode {
        Mode::Gui(initial) => run_app(initial),
        Mode::Wheel(file) => wheel::run_wheel(file),
        Mode::Trigger => wheel::run_trigger(),
        Mode::Links => wheel::run_links(),
        Mode::Daemon => {
            wheel::run_daemon();
            Ok(())
        }
        Mode::Help => {
            print_help();
            Ok(())
        }
    }
}

fn main() -> eframe::Result<()> {
    // Files passed on the command line are loaded immediately. This also makes
    // the app usable as a Thunar custom action: `hyprland_converter_gui %f`.
    let mode = parse_mode();
    if matches!(mode, Mode::Help | Mode::Daemon) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use image::GenericImageView;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hyprland-converter-test-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn app_with(input: PathBuf, format: &str) -> ConverterApp {
        let last_dir = input.parent().unwrap().to_path_buf();
        ConverterApp {
            input_file: Some(input),
            kind: Kind::Image,
            output_format: format.to_string(),
            output_override: None,
            overwrite: false,
            last_dir,
            status: Status::Idle,
            job: None,
            progress: None,
            wayland_drop_unsupported: false,
            preview_for: None,
            preview: None,
            model_stats: None,
            options: ConvertOptions::default(),
        }
    }

    #[test]
    fn detects_file_kinds() {
        assert_eq!(Kind::from_path(Path::new("a.PNG")), Kind::Image);
        assert_eq!(Kind::from_path(Path::new("a.tif")), Kind::Image);
        assert_eq!(Kind::from_path(Path::new("a.mp3")), Kind::Audio);
        assert_eq!(Kind::from_path(Path::new("a.mkv")), Kind::Video);
        assert_eq!(Kind::from_path(Path::new("a.glb")), Kind::Model);
        assert_eq!(Kind::from_path(Path::new("a.gltf")), Kind::Model);
        assert_eq!(Kind::from_path(Path::new("a.txt")), Kind::Other);
    }

    #[test]
    fn image_targets_offer_single_frame_gif() {
        let groups = target_groups(Kind::Image);
        let (title, formats) = groups
            .iter()
            .find(|(title, _)| *title == "Single-frame GIF")
            .expect("photo targets should include a GIF group");
        assert_eq!(*title, "Single-frame GIF");
        assert_eq!(formats, &vec!["gif"]);
        assert!(
            !groups[0].1.contains(&"gif"),
            "GIF should have its own clearly labelled group"
        );
        assert_eq!(target_color("Single-frame GIF"), WARN);
    }

    #[test]
    fn flattens_an_animated_gif_to_one_frame() {
        use image::AnimationDecoder;

        let dir = temp_dir("gif-flatten");
        let input = dir.join("animated.gif");
        {
            let file = fs::File::create(&input).unwrap();
            let mut encoder = image::codecs::gif::GifEncoder::new(file);
            for color in [image::Rgba([255, 0, 0, 255]), image::Rgba([0, 255, 0, 255])] {
                encoder
                    .encode_frame(image::Frame::new(image::RgbaImage::from_pixel(4, 4, color)))
                    .unwrap();
            }
        }

        let output = dir.join("single.gif");
        convert_file(&input, &output, ConvertOptions::default()).unwrap();
        let file = fs::File::open(&output).unwrap();
        let decoder = image::codecs::gif::GifDecoder::new(file).unwrap();
        assert_eq!(decoder.into_frames().collect_frames().unwrap().len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_ffmpeg_progress_lines() {
        assert_eq!(parse_ffmpeg_progress("out_time_ms=1500000"), Some(1.5));
        assert_eq!(parse_ffmpeg_progress("out_time_us=2500000"), Some(2.5));
        assert_eq!(parse_ffmpeg_progress("out_time=00:00:01.500000"), None);
        assert_eq!(parse_ffmpeg_progress("progress=continue"), None);
        assert_eq!(parse_ffmpeg_progress("garbage"), None);
    }

    #[test]
    fn default_output_never_overwrites_input() {
        let dir = temp_dir("output");
        let input = dir.join("photo.png");
        fs::write(&input, b"x").unwrap();

        let app = app_with(input.clone(), "png");
        assert_eq!(app.output_path().unwrap(), dir.join("photo_converted.png"));

        let app = app_with(input, "jpg");
        assert_eq!(app.output_path().unwrap(), dir.join("photo.jpg"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn honours_matching_output_override() {
        let dir = temp_dir("override");
        let input = dir.join("photo.png");
        fs::write(&input, b"x").unwrap();

        let mut app = app_with(input, "jpg");
        app.output_override = Some(dir.join("custom.jpg"));
        assert_eq!(app.output_path().unwrap(), dir.join("custom.jpg"));

        // A stale override with the wrong extension is ignored.
        app.output_override = Some(dir.join("custom.png"));
        assert_eq!(app.output_path().unwrap(), dir.join("photo.jpg"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn converts_png_with_alpha_to_jpeg_and_webp() {
        let dir = temp_dir("image");
        let input = dir.join("in.png");
        image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 0, 0, 128]))
            .save(&input)
            .unwrap();

        let jpg = dir.join("out.jpg");
        convert_file(&input, &jpg, ConvertOptions::default()).unwrap();
        assert!(fs::metadata(&jpg).unwrap().len() > 0);
        assert_eq!(image::open(&jpg).unwrap().dimensions(), (4, 4));

        let webp = dir.join("out.webp");
        convert_file(&input, &webp, ConvertOptions::default()).unwrap();
        assert!(fs::metadata(&webp).unwrap().len() > 0);

        // Photos become a single-frame GIF.
        let gif = dir.join("out.gif");
        convert_file(&input, &gif, ConvertOptions::default()).unwrap();
        assert!(fs::metadata(&gif).unwrap().len() > 0);
        assert_eq!(image::open(&gif).unwrap().dimensions(), (4, 4));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn formats_sizes_and_paths() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(2048), "2.0 KB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(shorten_path("/short/path.png", 40), "/short/path.png");
        assert!(shorten_path(&"/very/long/path/".repeat(20), 20).contains('…'));
    }

    #[test]
    fn converts_audio_with_ffmpeg_when_available() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return; // ffmpeg is optional; skip the test if it is not installed.
        }
        let dir = temp_dir("audio");
        let input = dir.join("in.wav");
        let made = Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=0.2",
            ])
            .arg(&input)
            .status()
            .unwrap();
        assert!(made.success());

        let output = dir.join("out.mp3");
        convert_file(&input, &output, ConvertOptions::default()).unwrap();
        assert!(fs::metadata(&output).unwrap().len() > 0);

        let _ = fs::remove_dir_all(&dir);
    }

    fn make_test_video(path: &Path) -> bool {
        Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=1.2:size=160x120:rate=10",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1.2",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(path)
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    #[test]
    fn converts_first_seconds_of_video_to_gif() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let dir = temp_dir("video-gif");
        let input = dir.join("in.mp4");
        if !make_test_video(&input) {
            let _ = fs::remove_dir_all(&dir);
            return;
        }

        let output = dir.join("out.gif");
        let options = ConvertOptions {
            gif_seconds: 1,
            gif_fps: 5,
            gif_width: 160,
        };
        let seen = std::sync::Mutex::new(Vec::<f32>::new());
        convert_file_with_progress(&input, &output, options, &|value| {
            seen.lock().unwrap().push(value);
        })
        .unwrap();
        assert!(fs::metadata(&output).unwrap().len() > 0);
        assert_eq!(seen.into_inner().unwrap().last().copied(), Some(1.0));
        let gif = image::open(&output).unwrap();
        assert_eq!(gif.dimensions().0, 160);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_audio_from_video() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let dir = temp_dir("video-audio");
        let input = dir.join("in.mp4");
        if !make_test_video(&input) {
            let _ = fs::remove_dir_all(&dir);
            return;
        }

        let output = dir.join("out.mp3");
        convert_file(&input, &output, ConvertOptions::default()).unwrap();
        assert!(fs::metadata(&output).unwrap().len() > 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn converts_between_3d_model_formats() {
        let dir = temp_dir("model");
        let input = dir.join("triangle.obj");
        fs::write(
            &input,
            b"v 0 0 0\nv 1 0 0\nv 0 1 0\nvn 0 0 1\nf 1//1 2//1 3//1\n",
        )
        .unwrap();

        for extension in ["obj", "stl", "ply", "glb"] {
            let output = dir.join(format!("triangle_out.{extension}"));
            convert_file(&input, &output, ConvertOptions::default()).unwrap();
            assert!(
                fs::metadata(&output).unwrap().len() > 0,
                "{extension} empty"
            );
            let model = mesh::load(&output).unwrap();
            assert_eq!(model.triangle_count(), 1, "{extension} triangles");
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
