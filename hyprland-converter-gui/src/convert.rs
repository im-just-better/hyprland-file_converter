//! File kinds, output names and the conversions themselves. Images and 3D models
//! are converted in-process, audio and video through `ffmpeg`.

use crate::job::Job;
use crate::{gif, mesh};
use anyhow::{Context, Result, bail};
use image::{ColorType, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Rgb, RgbImage, Rgba};
use jpeg_encoder::SamplingFactor;
use std::fs::File;
use std::io::{BufRead, BufWriter, Cursor, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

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
            extract_audio(input, output, &target, job)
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
        ImageFormat::Jpeg => return write_jpeg(&flatten_on_white(image), output),
        ImageFormat::Gif => return gif::write_still(&image.into_rgba8(), create(output)?),
        ImageFormat::Bmp | ImageFormat::WebP if alpha => image.into_rgba8().into(),
        ImageFormat::Bmp | ImageFormat::WebP => image.into_rgb8().into(),
        ImageFormat::Tiff if image.color() == ColorType::La16 => image.into_rgba16().into(),
        ImageFormat::Tiff if image.color() == ColorType::La8 => image.into_rgba8().into(),
        _ => image,
    };

    // Some encoders write single bytes, which is much faster in memory.
    let mut bytes = Cursor::new(Vec::new());
    image
        .write_to(&mut bytes, format)
        .and_then(|()| Ok(std::fs::write(output, bytes.into_inner())?))
        .with_context(|| format!("Could not write {}", output.display()))
}

fn create(output: &Path) -> Result<BufWriter<File>> {
    File::create(output)
        .map(BufWriter::new)
        .with_context(|| format!("Could not create {}", output.display()))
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
fn flatten_on_white(image: DynamicImage) -> RgbImage {
    if !image.color().has_alpha() {
        return image.into_rgb8();
    }
    let image = image.into_rgba8();
    RgbImage::from_par_fn(image.width(), image.height(), |x, y| {
        let Rgba([r, g, b, alpha]) = *image.get_pixel(x, y);
        let blend = |channel: u8| {
            let (channel, alpha) = (u16::from(channel), u16::from(alpha));
            ((channel * alpha + 255 * (255 - alpha) + 127) / 255) as u8
        };
        Rgb([r, g, b].map(blend))
    })
}

fn write_jpeg(image: &RgbImage, output: &Path) -> Result<()> {
    let side = |value| u16::try_from(value).context("The picture is too large for a JPEG.");
    let (width, height) = (side(image.width())?, side(image.height())?);
    let mut bytes = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut bytes, 75);
    // Keep the full color resolution.
    encoder.set_sampling_factor(SamplingFactor::F_1_1);
    encoder
        .encode(image, width, height, jpeg_encoder::ColorType::Rgb)
        .map_err(anyhow::Error::from)
        .and_then(|()| Ok(std::fs::write(output, &bytes)?))
        .with_context(|| format!("Could not write {}", output.display()))
}

fn convert_audio(input: &Path, output: &Path, target: &str, job: &Job) -> Result<()> {
    let streams = matches!(target, "aac" | "m4a" | "ogg")
        .then(|| probe(input))
        .flatten();
    let copy = streams.is_some_and(|streams| streams.audio_fits(target));
    let mut command = ffmpeg(&[], input);
    // Cover art is a video stream. Only these formats get it right by default;
    // others fail or turn the picture into a video.
    if !matches!(target, "mp3" | "flac") {
        command.arg("-vn");
    }
    if copy {
        command.args(["-c:a", "copy"]);
    }
    run_ffmpeg(command, input, output, job)
}

/// Extracts the first audio stream from a video.
fn extract_audio(input: &Path, output: &Path, target: &str, job: &Job) -> Result<()> {
    let copy = target != "wav" && probe(input).is_some_and(|streams| streams.audio_fits(target));
    let mut command = ffmpeg(&[], input);
    command.args(["-vn", "-map", "0:a:0"]);
    if copy {
        command.args(["-c:a", "copy"]);
    }
    run_ffmpeg(command, input, output, job)
}

fn convert_video(input: &Path, output: &Path, target: &str, job: &Job) -> Result<()> {
    let streams = probe(input).unwrap_or_default();
    // These old containers lack timestamps that others need.
    let complete = !matches!(extension_of(input).as_str(), "avi" | "mpg" | "mpeg");
    let copy_video = complete && streams.video_fits(target);
    let copy_audio = complete && streams.audio_fits(target);

    let result = encode_video(input, output, target, (copy_video, copy_audio), job);
    // Some streams cannot be moved as they are, or bring back parts that were cut
    // out. Encoding always works.
    let copied = copy_video || copy_audio;
    let good = || !copied || (result.is_ok() && same_length(input, output));
    if job.is_cancelled() || good() {
        return result;
    }
    encode_video(input, output, target, (false, false), job)
}

fn encode_video(
    input: &Path,
    output: &Path,
    target: &str,
    (copy_video, copy_audio): (bool, bool),
    job: &Job,
) -> Result<()> {
    let mut command = ffmpeg(&[], input);
    if copy_video {
        command.args(["-c:v", "copy"]);
    } else {
        // H.264 cannot store odd sizes, and players expect 4:2:0 color in MP4.
        command.args(match target {
            // Real-time mode looks the same and is ten times faster.
            "webm" => [
                ["-c:v", "libvpx-vp9"],
                ["-deadline", "realtime"],
                ["-cpu-used", "6"],
                ["-row-mt", "1"],
                ["-tile-columns", "6"],
            ]
            .as_flattened(),
            // The lower CRF makes up for the quality that the preset costs.
            "mp4" => [
                ["-vf", "crop=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p"],
                ["-c:v", "libx264"],
                ["-preset", "veryfast"],
                ["-crf", "21"],
            ]
            .as_flattened(),
            "mkv" => [
                ["-vf", "crop=trunc(iw/2)*2:trunc(ih/2)*2"],
                ["-c:v", "libx264"],
                ["-preset", "veryfast"],
                ["-crf", "21"],
            ]
            .as_flattened(),
            _ => &["-vf", "crop=trunc(iw/2)*2:trunc(ih/2)*2"],
        });
    }
    if copy_audio {
        command.args(["-c:a", "copy"]);
    }
    run_ffmpeg(command, input, output, job)
}

fn same_length(one: &Path, other: &Path) -> bool {
    match (media_duration(one), media_duration(other)) {
        (Some(one), Some(other)) => (one - other).abs() < 0.15,
        _ => true,
    }
}

/// The codecs of the streams that ffmpeg picks by default.
#[derive(Debug, Default, PartialEq)]
struct Streams {
    video: String,
    pixels: String,
    rotated: bool,
    /// Trimmed without encoding: the file still has what comes before the start,
    /// and players skip it.
    trimmed: bool,
    audio: String,
}

impl Streams {
    /// Whether the picture can move to another container without encoding it
    /// again, which is instant and keeps the quality.
    fn video_fits(&self, target: &str) -> bool {
        // Not every container stores the rotation that phones add.
        !self.rotated
            && !self.trimmed
            && match target {
                "mp4" => self.video == "h264" && self.pixels == "yuv420p",
                "mkv" => matches!(self.video.as_str(), "h264" | "hevc" | "vp8" | "vp9" | "av1"),
                "webm" => matches!(self.video.as_str(), "vp8" | "vp9" | "av1"),
                _ => false,
            }
    }

    fn audio_fits(&self, target: &str) -> bool {
        let fitting: &[&str] = match target {
            "mp3" => &["mp3"],
            "aac" | "m4a" => &["aac"],
            "ogg" => &["vorbis", "opus"],
            "mp4" => &["aac", "mp3"],
            "mkv" => &["aac", "mp3", "ac3", "eac3", "flac", "opus", "vorbis"],
            "webm" => &["opus", "vorbis"],
            _ => &[],
        };
        !self.trimmed && fitting.contains(&self.audio.as_str())
    }
}

/// Reads the codecs. `None` when ffprobe is unavailable or fails.
fn probe(input: &Path) -> Option<Streams> {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-of", "json"])
        .args(["-read_intervals", "%+#20", "-show_entries"])
        .arg(
            "stream=codec_type,codec_name,pix_fmt:stream_side_data=rotation\
             :packet=codec_type,pts_time",
        )
        .arg(input)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    parse_streams(&output.stdout)
}

/// With several streams of a kind ffmpeg prefers the best one, so only copy when
/// there is no choice.
fn parse_streams(json: &[u8]) -> Option<Streams> {
    let json: serde_json::Value = serde_json::from_slice(json).ok()?;
    let only = |kind: &str| {
        let mut found = json["streams"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|stream| stream["codec_type"] == kind);
        found.next().filter(|_| found.next().is_none())
    };
    let text = |stream: Option<&serde_json::Value>, name: &str| {
        let value = stream.and_then(|stream| stream[name].as_str());
        value.unwrap_or_default().to_string()
    };
    let (video, audio) = (only("video"), only("audio"));
    Some(Streams {
        video: text(video, "codec_name"),
        pixels: text(video, "pix_fmt"),
        rotated: video
            .and_then(|video| video["side_data_list"].as_array())
            .into_iter()
            .flatten()
            .any(|data| data["rotation"].as_f64().is_some_and(|angle| angle != 0.0)),
        trimmed: json["packets"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|packet| {
                // Encoders put a few hundredths of silence before the sound.
                let start = if packet["codec_type"] == "video" {
                    0.0
                } else {
                    -0.1
                };
                let time = packet["pts_time"]
                    .as_str()
                    .and_then(|time| time.parse().ok());
                time.is_some_and(|time: f64| time < start)
            }),
        audio: text(audio, "codec_name"),
    })
}

/// Saves the first `options.gif_seconds` of a video as a looping GIF. ffmpeg
/// only decodes and shrinks it; its own GIF colors take many times longer.
fn convert_video_to_gif(
    input: &Path,
    output: &Path,
    options: ConvertOptions,
    job: &Job,
) -> Result<()> {
    let fps = options.gif_fps.clamp(1, 100);
    let width = options.gif_width.max(2);
    let seconds = options.gif_seconds.max(1);
    // Small videos keep their size.
    let filter = format!("fps={fps},scale='min({width},iw)':-1:flags=lanczos");
    let mut command = ffmpeg(&["-t", &seconds.to_string()], input);
    command.args(["-an", "-sn", "-vf", &filter]).args([
        "-f",
        "image2pipe",
        "-c:v",
        "ppm",
        "pipe:1",
    ]);

    let mut size = (0, 0);
    let expected = (fps * seconds) as f32;
    let frames = finished(job.stream(&mut command, |mut pictures| {
        let mut frames = Vec::new();
        while !job.is_cancelled()
            && let Some((found, pixels)) = read_ppm(&mut pictures)
        {
            size = found;
            frames.push(pixels);
            // Leave some for the colors.
            job.report(frames.len() as f32 / expected * 0.8);
        }
        frames
    }))?;
    if frames.is_empty() {
        bail!("The video has no picture.");
    }
    gif::write_clip(size, &frames, fps, create(output)?)?;
    job.report(1.0);
    Ok(())
}

/// Reads one picture of a PPM stream: `P6`, the size, `255` and the pixels.
fn read_ppm(stream: &mut impl BufRead) -> Option<((u32, u32), Vec<u8>)> {
    let mut header = String::new();
    for _ in 0..3 {
        stream.read_line(&mut header).ok()?;
    }
    let mut fields = header.split_whitespace().skip(1);
    let mut number = || fields.next()?.parse::<u32>().ok();
    let (width, height) = (number()?, number()?);
    let length = width as usize * height as usize * 3;
    let mut pixels = Vec::with_capacity(length);
    stream.take(length as u64).read_to_end(&mut pixels).ok()?;
    (pixels.len() == length).then_some(((width, height), pixels))
}

/// ffmpeg reading `input`. The input options apply before decoding.
fn ffmpeg(input_options: &[&str], input: &Path) -> Command {
    let mut command = Command::new("ffmpeg");
    command
        .args(["-y", "-hide_banner", "-loglevel", "error"])
        .args(["-nostdin", "-nostats"])
        .args(input_options)
        .arg("-i")
        .arg(input);
    command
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

fn run_ffmpeg(mut command: Command, input: &Path, output: &Path, job: &Job) -> Result<()> {
    command.args(["-progress", "pipe:1"]).arg(output);
    // Do not wait for the length; it is only needed for the progress bar.
    let length = OnceLock::new();
    std::thread::scope(|scope| {
        scope.spawn(|| length.set(media_duration(input).filter(|seconds| *seconds > 0.0)));
        finished(job.run(&mut command, |line| {
            let done = parse_ffmpeg_progress(line)?;
            Some((done / (*length.get()?)?) as f32)
        }))
    })
}

fn finished<T>(result: std::io::Result<Result<T, String>>) -> Result<T> {
    match result {
        Ok(Ok(value)) => Ok(value),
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
    fn copies_only_streams_that_fit() {
        let phone = br#"{"streams": [
            {"codec_type": "video", "codec_name": "h264", "pix_fmt": "yuv420p",
             "side_data_list": [{}, {"rotation": -90}]},
            {"codec_type": "audio", "codec_name": "aac"}]}"#;
        let streams = parse_streams(phone).unwrap();
        assert!(!streams.video_fits("mkv") && streams.audio_fits("mkv"));
        let streams = Streams {
            rotated: false,
            ..streams
        };
        assert!(streams.video_fits("mkv") && streams.video_fits("mp4"));
        assert!(!streams.video_fits("webm") && !streams.audio_fits("webm"));
        assert!(!streams.audio_fits("mp3") && streams.audio_fits("m4a"));

        let trimmed = br#"{"packets": [{"codec_type": "video", "pts_time": "-1.5"}],
            "streams": [{"codec_type": "video", "codec_name": "h264", "pix_fmt": "yuv420p"}]}"#;
        assert!(!parse_streams(trimmed).unwrap().video_fits("mp4"));

        let two = br#"{"streams": [{"codec_type": "audio", "codec_name": "aac"},
            {"codec_type": "audio", "codec_name": "aac"}]}"#;
        assert_eq!(parse_streams(two).unwrap(), Streams::default());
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

    /// `BENCH="photo.jpg:png photo.jpg:gif" cargo test --release bench_convert -- --ignored --nocapture`
    #[test]
    #[ignore = "benchmark"]
    fn bench_convert() {
        let dir = temp_dir("bench");
        for pair in std::env::var("BENCH").unwrap_or_default().split(' ') {
            let Some((input, ext)) = pair.rsplit_once(':') else {
                continue;
            };
            let output = dir.join(format!("out.{ext}"));
            let start = std::time::Instant::now();
            let result = convert_file(
                Path::new(input),
                &output,
                ConvertOptions::default(),
                &Job::default(),
            );
            let size = fs::metadata(&output).map_or(0, |meta| meta.len());
            println!(
                "{:>10} -> {ext:5} {:8.0} ms {:>9} {}",
                file_name(Path::new(input)),
                start.elapsed().as_secs_f64() * 1000.0,
                human_size(size),
                result.map_or_else(|err| format!("{err:#}"), |()| String::new())
            );
            if let Some(keep) = std::env::var_os("KEEP") {
                let _ = fs::copy(&output, Path::new(&keep).join(format!("out.{ext}")));
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
