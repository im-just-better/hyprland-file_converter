//! File kinds, output names and the conversions themselves. Images and 3D models
//! are converted in-process, audio and video through `ffmpeg`.

use crate::job::Job;
use crate::mesh;
use anyhow::{Context, Result, bail};
use image::{ColorType, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Rgb, RgbImage, Rgba};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const IMAGE_FORMATS: &[&str] = &["png", "jpg", "jpeg", "bmp", "gif", "webp", "tiff"];
const AUDIO_FORMATS: &[&str] = &["mp3", "wav", "flac", "aac", "ogg", "m4a", "wma"];
const VIDEO_FORMATS: &[&str] = &[
    "mp4", "mov", "avi", "mkv", "wmv", "webm", "flv", "mpg", "mpeg",
];
const MODEL_INPUT_FORMATS: &[&str] = &["glb", "gltf", "obj", "stl", "ply"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Image,
    Audio,
    Video,
    Model,
    Other,
}

impl Kind {
    pub fn from_path(path: &Path) -> Self {
        match extension_of(path).as_str() {
            ext if ext == "tif" || IMAGE_FORMATS.contains(&ext) => Kind::Image,
            ext if AUDIO_FORMATS.contains(&ext) => Kind::Audio,
            ext if VIDEO_FORMATS.contains(&ext) => Kind::Video,
            ext if MODEL_INPUT_FORMATS.contains(&ext) => Kind::Model,
            _ => Kind::Other,
        }
    }

    pub fn label(self) -> &'static str {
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
pub struct ConvertOptions {
    /// Length of the GIF clip in seconds (first N seconds of the video).
    pub gif_seconds: u32,
    pub gif_fps: u32,
    pub gif_width: u32,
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

pub fn extension_of(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase()
}

pub fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

pub fn human_size(bytes: u64) -> String {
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

/// A path next to the input that does not exist yet.
pub fn unique_output(input: &Path, ext: &str) -> PathBuf {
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

// ---------------------------------------------------------------------------
// Conversion
// ---------------------------------------------------------------------------

/// Converts by the extensions of both paths. `output` must not exist yet: it is
/// deleted again when the conversion fails or is cancelled. Only ffmpeg reports
/// progress and can be cancelled; images and 3D models are quick.
pub fn convert_file(input: &Path, output: &Path, options: ConvertOptions, job: &Job) -> Result<()> {
    let target = extension_of(output);
    let result = match Kind::from_path(input) {
        Kind::Image => convert_image(input, output, &target),
        Kind::Model => convert_model(input, output, &target),
        Kind::Audio => convert_audio(input, output, &target, job),
        Kind::Video if target == "gif" => convert_video_to_gif(input, output, options, job),
        Kind::Video if AUDIO_FORMATS.contains(&target.as_str()) => {
            extract_audio(input, output, job)
        }
        Kind::Video => convert_video(input, output, &target, job),
        Kind::Other => bail!("Unsupported file type"),
    };
    if result.is_err() {
        let _ = std::fs::remove_file(output);
    }
    result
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
        read_image(input).with_context(|| format!("Could not read image {}", input.display()))?;

    // Give every encoder pixels it accepts.
    let alpha = image.color().has_alpha();
    let image = match format {
        ImageFormat::Jpeg => flatten_on_white(image),
        ImageFormat::Bmp | ImageFormat::Gif | ImageFormat::WebP if alpha => {
            image.into_rgba8().into()
        }
        ImageFormat::Bmp | ImageFormat::Gif | ImageFormat::WebP => image.into_rgb8().into(),
        ImageFormat::Tiff if image.color() == ColorType::La16 => image.into_rgba16().into(),
        ImageFormat::Tiff if image.color() == ColorType::La8 => image.into_rgba8().into(),
        _ => image,
    };

    let file = std::fs::File::create(output)
        .with_context(|| format!("Could not create {}", output.display()))?;
    let mut writer = std::io::BufWriter::new(file);
    image
        .write_to(&mut writer, format)
        .with_context(|| format!("Could not write {}", output.display()))?;
    writer
        .flush()
        .with_context(|| format!("Could not write {}", output.display()))
}

/// Detects the format from the contents, because downloaded images often have
/// the wrong extension, and applies the rotation that cameras store as metadata.
fn read_image(input: &Path) -> Result<DynamicImage> {
    let mut decoder = ImageReader::open(input)?
        .with_guessed_format()?
        .into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image)
}

/// JPEG has no transparency. Dropping it would reveal the hidden color of
/// transparent pixels, which is usually black.
fn flatten_on_white(image: DynamicImage) -> DynamicImage {
    if !image.color().has_alpha() {
        return image.into_rgb8().into();
    }
    let image = image.into_rgba8();
    RgbImage::from_fn(image.width(), image.height(), |x, y| {
        let Rgba([r, g, b, alpha]) = *image.get_pixel(x, y);
        let blend = |channel: u8| {
            let (channel, alpha) = (u16::from(channel), u16::from(alpha));
            ((channel * alpha + 255 * (255 - alpha) + 127) / 255) as u8
        };
        Rgb([r, g, b].map(blend))
    })
    .into()
}

fn convert_audio(input: &Path, output: &Path, target: &str, job: &Job) -> Result<()> {
    let mut command = ffmpeg(input);
    // Cover art is a video stream. Only these formats get it right by default;
    // others fail or turn the picture into a video.
    if !matches!(target, "mp3" | "flac") {
        command.arg("-vn");
    }
    run_ffmpeg(command.arg(output), media_duration(input), job)
}

/// Extracts the first audio stream from a video.
fn extract_audio(input: &Path, output: &Path, job: &Job) -> Result<()> {
    let mut command = ffmpeg(input);
    command.args(["-vn", "-map", "0:a:0"]).arg(output);
    run_ffmpeg(&mut command, media_duration(input), job)
}

fn convert_video(input: &Path, output: &Path, target: &str, job: &Job) -> Result<()> {
    // H.264 cannot store odd sizes, and players expect 4:2:0 color in MP4.
    let filter = match target {
        "webm" => "null",
        "mp4" => "crop=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p",
        _ => "crop=trunc(iw/2)*2:trunc(ih/2)*2",
    };
    let mut command = ffmpeg(input);
    command.args(["-vf", filter]).arg(output);
    run_ffmpeg(&mut command, media_duration(input), job)
}

/// Saves the first `options.gif_seconds` of a video as a looping GIF using
/// ffmpeg's palette pipeline (far better colours than a plain GIF encode).
fn convert_video_to_gif(
    input: &Path,
    output: &Path,
    options: ConvertOptions,
    job: &Job,
) -> Result<()> {
    let fps = options.gif_fps.max(1);
    let width = options.gif_width.max(2);
    let seconds = options.gif_seconds.max(1);
    // Small videos keep their size.
    let filter = format!(
        "fps={fps},scale='min({width},iw)':-1:flags=lanczos,split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=bayer:bayer_scale=3"
    );
    let clip = f64::from(seconds);
    let length = media_duration(input).map_or(clip, |total| total.min(clip));
    // Limit the input: the palette step reads all of it before the first frame.
    let mut command = ffmpeg_with(&["-t", &seconds.to_string()], input);
    command.args(["-vf", &filter, "-loop", "0"]).arg(output);
    run_ffmpeg(&mut command, Some(length), job)
}

/// ffmpeg reading `input` and reporting machine-readable progress. The input
/// options apply before decoding.
fn ffmpeg_with(input_options: &[&str], input: &Path) -> Command {
    let mut command = Command::new("ffmpeg");
    command
        .args(["-y", "-hide_banner", "-loglevel", "error", "-nostdin"])
        .args(["-progress", "pipe:1", "-nostats"])
        .args(input_options)
        .arg("-i")
        .arg(input);
    command
}

fn ffmpeg(input: &Path) -> Command {
    ffmpeg_with(&[], input)
}

/// Total media duration in seconds, used to turn ffmpeg's `out_time` into a
/// progress fraction. `None` when ffprobe is unavailable or cannot read it.
fn media_duration(input: &Path) -> Option<f64> {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration"])
        .args(["-of", "default=nw=1:nk=1"])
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

fn run_ffmpeg(command: &mut Command, seconds: Option<f64>, job: &Job) -> Result<()> {
    let seconds = seconds.filter(|seconds| *seconds > 0.0);
    match job.run(command, |line| {
        Some((parse_ffmpeg_progress(line)? / seconds?) as f32)
    }) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(errors)) => bail!("{}", ffmpeg_error(&errors)),
        Err(err) if err.kind() == ErrorKind::NotFound => {
            bail!("ffmpeg is not installed.")
        }
        Err(err) => Err(err).context("Could not run ffmpeg"),
    }
}

/// The first line names the cause; later ones only describe the consequences.
fn ffmpeg_error(errors: &str) -> String {
    if errors.contains("matches no streams") {
        return "The video has no sound.".into();
    }
    let cause = errors.lines().map(str::trim).find(|line| !line.is_empty());
    let cause = cause.unwrap_or("stopped unexpectedly");
    // Drop the "[libx264 @ 0x55...]" prefix.
    let cause = cause
        .strip_prefix('[')
        .and_then(|rest| rest.split_once("] "))
        .map_or(cause, |(_, message)| message);
    format!("ffmpeg: {cause}")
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
        convert_file(&input, &output, ConvertOptions::default(), &Job::default()).unwrap();
        let file = std::io::BufReader::new(fs::File::open(&output).unwrap());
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
        convert_file(&input, &jpg, ConvertOptions::default(), &Job::default()).unwrap();
        assert!(fs::metadata(&jpg).unwrap().len() > 0);
        assert_eq!(image::open(&jpg).unwrap().dimensions(), (4, 4));

        let webp = dir.join("out.webp");
        convert_file(&input, &webp, ConvertOptions::default(), &Job::default()).unwrap();
        assert!(fs::metadata(&webp).unwrap().len() > 0);

        // Photos become a single-frame GIF.
        let gif = dir.join("out.gif");
        convert_file(&input, &gif, ConvertOptions::default(), &Job::default()).unwrap();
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
        convert_file(&input, &output, ConvertOptions::default(), &Job::default()).unwrap();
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
        let job = Job::default();
        convert_file(&input, &output, options, &job).unwrap();
        assert!(fs::metadata(&output).unwrap().len() > 0);
        assert_eq!(job.fraction(), 1.0);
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
        convert_file(&input, &output, ConvertOptions::default(), &Job::default()).unwrap();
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
            convert_file(&input, &output, ConvertOptions::default(), &Job::default()).unwrap();
            assert!(
                fs::metadata(&output).unwrap().len() > 0,
                "{extension} empty"
            );
            let model = mesh::load(&output).unwrap();
            assert_eq!(model.triangle_count(), 1, "{extension} triangles");
        }

        let _ = fs::remove_dir_all(&dir);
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

    fn convert(input: &Path, output: &Path) -> Result<()> {
        convert_file(input, output, ConvertOptions::default(), &Job::default())
    }

    /// Creates a file with ffmpeg. False when ffmpeg is not installed.
    fn ffmpeg_makes(arguments: &str, output: &Path) -> bool {
        Command::new("ffmpeg")
            .args(["-y", "-loglevel", "error"])
            .args(arguments.split(' '))
            .arg(output)
            .status()
            .is_ok_and(|status| status.success())
    }

    #[test]
    fn transparent_pixels_become_white_in_jpeg() {
        let dir = temp_dir("white");
        let (input, output) = (dir.join("in.png"), dir.join("out.jpg"));
        image::RgbaImage::new(16, 16).save(&input).unwrap();
        convert(&input, &output).unwrap();
        let pixel = image::open(&output).unwrap().to_rgb8().get_pixel(8, 8).0;
        assert!(pixel.iter().all(|value| *value > 250), "{pixel:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_pixel_type_converts_to_every_image_format() {
        let dir = temp_dir("pixels");
        for (index, color) in [
            ColorType::L8,
            ColorType::La8,
            ColorType::Rgb8,
            ColorType::Rgba8,
            ColorType::L16,
            ColorType::La16,
            ColorType::Rgb16,
            ColorType::Rgba16,
        ]
        .into_iter()
        .enumerate()
        {
            let input = dir.join(format!("{index}.png"));
            DynamicImage::new(4, 4, color).save(&input).unwrap();
            for target in ["png", "jpg", "webp", "bmp", "gif", "tiff"] {
                let output = dir.join(format!("{index}-out.{target}"));
                convert(&input, &output).unwrap_or_else(|err| panic!("{color:?}: {err:#}"));
                assert_eq!(image::open(&output).unwrap().dimensions(), (4, 4));
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_mislabeled_images_and_removes_failed_outputs() {
        let dir = temp_dir("mislabeled");
        let (input, output) = (dir.join("really-a-png.jpg"), dir.join("out.bmp"));
        DynamicImage::new_rgb8(4, 4)
            .save_with_format(&input, ImageFormat::Png)
            .unwrap();
        convert(&input, &output).unwrap();

        let (broken, output) = (dir.join("broken.mp4"), dir.join("broken.webm"));
        fs::write(&broken, "not a video").unwrap();
        assert!(convert(&broken, &output).is_err());
        assert!(!output.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn applies_the_camera_rotation() {
        let dir = temp_dir("rotation");
        let (input, output) = (dir.join("in.jpg"), dir.join("out.png"));
        let mut jpeg = Vec::new();
        DynamicImage::new_rgb8(32, 16)
            .write_to(&mut std::io::Cursor::new(&mut jpeg), ImageFormat::Jpeg)
            .unwrap();
        // An EXIF segment with only the orientation tag: rotate by 90 degrees.
        let exif = b"\xff\xe1\x00\x22Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\
            \x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        jpeg.splice(2..2, exif.iter().copied());
        fs::write(&input, jpeg).unwrap();
        convert(&input, &output).unwrap();
        assert_eq!(image::open(&output).unwrap().dimensions(), (16, 32));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn converts_unusual_videos_and_songs() {
        let dir = temp_dir("unusual");
        let video = dir.join("odd.mkv");
        if !ffmpeg_makes(
            "-f lavfi -i testsrc=d=1:s=161x121 -pix_fmt yuv420p -c:v ffv1",
            &video,
        ) {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        convert(&video, &dir.join("odd.mp4")).unwrap();
        // Small videos are not enlarged.
        convert(&video, &dir.join("odd.gif")).unwrap();
        let gif = image::open(dir.join("odd.gif")).unwrap();
        assert_eq!(gif.dimensions(), (161, 121));
        let silent = convert(&video, &dir.join("odd.mp3")).unwrap_err();
        assert_eq!(silent.to_string(), "The video has no sound.");

        let song = dir.join("cover.mp3");
        assert!(ffmpeg_makes(
            "-f lavfi -i sine=d=1 -f lavfi -i color=s=33x33:d=0.04 -map 0 -map 1 \
             -c:v mjpeg -disposition:v attached_pic",
            &song
        ));
        for target in ["m4a", "ogg", "flac"] {
            convert(&song, &dir.join(format!("cover.{target}"))).unwrap();
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_the_cause_of_ffmpeg_errors() {
        assert_eq!(
            ffmpeg_error("[libx264 @ 0x55] height not divisible by 2\nConversion failed!\n"),
            "ffmpeg: height not divisible by 2"
        );
        assert_eq!(ffmpeg_error(""), "ffmpeg: stopped unexpectedly");
    }
}
