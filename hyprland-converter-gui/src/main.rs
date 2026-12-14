use anyhow::{Context, Result, bail};
use eframe::egui;
use image::{DynamicImage, ImageFormat};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

mod mesh;
mod tray;
mod wheel;

const IMAGE_FORMATS: &[&str] = &["png", "jpg", "jpeg", "bmp", "gif", "webp", "tiff"];
const AUDIO_FORMATS: &[&str] = &["mp3", "wav", "flac", "aac", "ogg", "m4a", "wma"];
const VIDEO_FORMATS: &[&str] = &[
    "mp4", "mov", "avi", "mkv", "wmv", "webm", "flv", "mpg", "mpeg",
];
const MODEL_INPUT_FORMATS: &[&str] = &["glb", "gltf", "obj", "stl", "ply"];

// ---------------------------------------------------------------------------
// Theme
// ---------------------------------------------------------------------------

pub(crate) const CARD: egui::Color32 = egui::Color32::from_rgb(21, 26, 38);
pub(crate) const BORDER: egui::Color32 = egui::Color32::from_rgb(40, 49, 69);
pub(crate) const TEXT: egui::Color32 = egui::Color32::from_rgb(232, 236, 245);
pub(crate) const MUTED: egui::Color32 = egui::Color32::from_rgb(143, 153, 174);
pub(crate) const FAINT: egui::Color32 = egui::Color32::from_rgb(92, 102, 124);
pub(crate) const ACCENT: egui::Color32 = egui::Color32::from_rgb(110, 139, 255);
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

// ---------------------------------------------------------------------------
// Paths / formatting
// ---------------------------------------------------------------------------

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

#[derive(Clone)]
enum Mode {
    /// Radial format wheel for one file (also used for file arguments).
    Wheel(Option<PathBuf>),
    /// Hyprland hotkey entry point: capture the selection, then open the wheel.
    Trigger,
    /// Hyprland hotkey entry point: open the YouTube link downloader wheel.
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
            wheel::run_daemon();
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
    wheel::spawn_self(&["--wheel", &path.to_string_lossy()]);
}

fn main() -> eframe::Result<()> {
    // A file argument opens the wheel directly, which also makes the app
    // usable as a Thunar custom action: `hyprland_converter_gui %f`.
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
