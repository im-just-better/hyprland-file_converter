//! File kinds, output names and the conversions themselves. Images and 3D models
//! are converted in-process, audio and video through `ffmpeg`.

use crate::job::Job;
use crate::upscale::Scale;
use crate::{gif, mesh, upscale_image, upscale_video, webp_decode};
use anyhow::{Context, Result, anyhow, bail};
use image::codecs::{png::PngEncoder, tiff::TiffEncoder, webp::WebPEncoder};
use image::{
    ColorType, DynamicImage, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Limits, Rgb,
    RgbImage, Rgba,
};
use jpeg_encoder::SamplingFactor;
use rayon::prelude::*;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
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

/// A path next to the input that did not exist. It is created empty, so that
/// nobody else picks the same name. The names are `photo.jpg` (only when the
/// extension changes), `photo_converted.jpg` and `photo_converted-1.jpg`; with a
/// `suffix` such as `_upscaled-2x` they start at `photo_upscaled-2x.jpg`.
pub fn reserve_output(input: &Path, ext: &str, suffix: Option<&str>) -> Result<PathBuf> {
    let dir = input
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = input
        .file_stem()
        .map_or_else(|| OsString::from("output"), OsString::from);
    let same = extension_of(input).eq_ignore_ascii_case(ext);
    // Built from bytes, so names that are not UTF-8 stay as they are.
    let named = |suffix: &str| {
        let mut name = stem.clone();
        name.push(suffix);
        name.push(".");
        name.push(ext);
        dir.join(name)
    };

    let first = (!same && suffix.is_none()).then(|| named(""));
    let suffix = suffix.unwrap_or("_converted");
    let numbered = (1..).map(|counter| named(&format!("{suffix}-{counter}")));
    let candidates = first.into_iter().chain([named(suffix)]).chain(numbered);
    reserve_first(candidates).with_context(|| format!("Cannot write to {}", dir.display()))
}

/// Creates the first of `candidates`, which never end, that does not exist: an
/// empty file.
pub fn reserve_first(candidates: impl Iterator<Item = PathBuf>) -> std::io::Result<PathBuf> {
    for candidate in candidates {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_) => return Ok(candidate),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    unreachable!("the candidates do not end")
}

// ---------------------------------------------------------------------------
// Conversion
// ---------------------------------------------------------------------------

/// Removes a file when dropped, unless it was disarmed. Also covers panics.
struct RemoveOnDrop<'a>(Option<&'a Path>);

impl Drop for RemoveOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(path) = self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Converts by the extensions of both paths. `output` may exist, but it must be
/// empty: it is deleted again when the conversion fails or is cancelled. Only
/// ffmpeg reports progress and can be stopped midway; images and 3D models are
/// quick, and their result is deleted afterwards.
pub fn convert_file(input: &Path, output: &Path, options: ConvertOptions, job: &Job) -> Result<()> {
    with_output(input, output, job, |input, output| {
        let target = extension_of(output);
        match Kind::from_path(input) {
            Kind::Image => convert_image(input, output, &target),
            Kind::Model => convert_model(input, output, &target),
            Kind::Audio => convert_audio(input, output, &target, job),
            Kind::Video if target == "gif" => convert_video_to_gif(input, output, options, job),
            Kind::Video if AUDIO_FORMATS.contains(&target.as_str()) => {
                extract_audio(input, output, &target, job)
            }
            Kind::Video => convert_video(input, output, &target, job),
            Kind::Other => bail!("Unsupported file type"),
        }
    })
}

/// Makes a picture or a video `scale` times larger, in the format of the extension of
/// `output`, which is handled like for `convert_file`.
/// The work runs in a process of its own, so that a crash in a graphics driver
/// does not end this one (`worker`); the tests run it here.
pub fn upscale_file(input: &Path, output: &Path, scale: Scale, job: &Job) -> Result<()> {
    with_output(input, output, job, |input, output| {
        if cfg!(test) {
            upscale_in_process(input, output, scale, job)
        } else {
            crate::worker::upscale(input, output, scale, job)
        }
    })
}

/// What the worker does: upscales in this process.
pub fn upscale_in_process(input: &Path, output: &Path, scale: Scale, job: &Job) -> Result<()> {
    match Kind::from_path(input) {
        Kind::Image => upscale_image::upscale_picture(input, output, scale, job),
        Kind::Video => upscale_video::upscale_video(input, output, scale, job),
        _ => bail!("Unsupported file type"),
    }
}

/// The extension of the file that upscaling `input` makes: a picture keeps its
/// own, MKV and WebM videos become MKV and the others MP4. Empty for what
/// cannot be upscaled.
pub fn upscaled_extension(input: &Path) -> String {
    match Kind::from_path(input) {
        Kind::Image => extension_of(input),
        Kind::Video => upscale_video::container_extension(input).into(),
        _ => String::new(),
    }
}

/// The size of a picture or video as it is shown, with its rotation applied, for
/// the wheel to offer sizes. Reads the header only. `None` when it cannot.
pub fn upscale_probe(input: &Path) -> Option<(u32, u32)> {
    match Kind::from_path(input) {
        Kind::Image => upscale_image::picture_size(input),
        Kind::Video => upscale_video::probe(input)
            .ok()
            .map(|info| (info.width, info.height)),
        _ => None,
    }
}

/// Why a picture or video of this `size` cannot be made `scale` times larger, in
/// words for the user; `Ok` if it can.
pub fn upscale_limit(input: &Path, size: (u32, u32), scale: Scale) -> Result<(), String> {
    let result = match Kind::from_path(input) {
        Kind::Image => upscale_image::check_dimensions(&upscaled_extension(input), size, scale),
        Kind::Video => upscale_video::check_dimensions(size, scale),
        _ => Ok(()),
    };
    result.map_err(|err| err.to_string())
}

/// Runs `work` on absolute paths, and removes `output` unless it succeeded
/// without being cancelled.
pub(crate) fn with_output(
    input: &Path,
    output: &Path,
    job: &Job,
    work: impl FnOnce(&Path, &Path) -> Result<()>,
) -> Result<()> {
    // A relative `Show: ep.mp4` would be taken for a protocol by ffmpeg, and
    // `-dash.mp4` for an option by ffprobe.
    let absolute = |path: &Path| {
        std::path::absolute(path).with_context(|| format!("Invalid path {}", path.display()))
    };
    let (input, output) = (absolute(input)?, absolute(output)?);
    let (input, output) = (input.as_path(), output.as_path());
    let mut cleanup = RemoveOnDrop(Some(output));

    let result = work(input, output);
    if result.is_ok() && job.is_cancelled() {
        bail!("Cancelled");
    }
    result?;
    cleanup.0 = None;
    Ok(())
}

fn convert_model(input: &Path, output: &Path, target: &str) -> Result<()> {
    let mut model = mesh::load(input)
        .with_context(|| format!("Could not read 3D model {}", input.display()))?;
    mesh::write(&mut model, output, target)
        .with_context(|| format!("Could not write 3D model {}", output.display()))
}

fn convert_image(input: &Path, output: &Path, target: &str) -> Result<()> {
    let format = image_format(target)?;
    let Source {
        image,
        profile,
        format: detected,
    } = read_image(input).with_context(|| format!("Could not read image {}", input.display()))?;
    let encoding = Encoding {
        jpeg_quality: 75,
        webp_quality: 85.0,
        lossy_webp: detected == Some(ImageFormat::Jpeg),
    };
    write_image(image, profile, format, encoding, output)
}

/// The format that a file name asks for.
pub(crate) fn image_format(target: &str) -> Result<ImageFormat> {
    Ok(match target {
        "png" => ImageFormat::Png,
        "jpg" | "jpeg" => ImageFormat::Jpeg,
        "bmp" => ImageFormat::Bmp,
        "gif" => ImageFormat::Gif,
        "webp" => ImageFormat::WebP,
        "tiff" | "tif" => ImageFormat::Tiff,
        other => bail!("Unsupported image output format: {other}"),
    })
}

/// How the lossy formats are written.
#[derive(Clone, Copy)]
pub(crate) struct Encoding {
    pub jpeg_quality: u8,
    pub webp_quality: f32,
    /// WebP is lossless unless the picture came from a lossy file.
    pub lossy_webp: bool,
}

/// Writes a picture in `format`, with the color profile where the format can
/// have one.
pub(crate) fn write_image(
    image: DynamicImage,
    profile: Option<Vec<u8>>,
    format: ImageFormat,
    encoding: Encoding,
    output: &Path,
) -> Result<()> {
    // The lossless format has one more pixel to give.
    let limit = MAX_WEBP_SIDE + u32::from(!encoding.lossy_webp);
    if format == ImageFormat::WebP && (image.width() > limit || image.height() > limit) {
        bail!("The picture is too large for a WebP.");
    }
    // Give every encoder pixels it accepts.
    let alpha = image.color().has_alpha();
    let image = match format {
        ImageFormat::Jpeg => {
            let image = flatten_on_white(image);
            // A gray picture stays gray, and keeps only a gray profile.
            let profile = fitting_profile(profile, image.color().has_color());
            return write_jpeg(&image, profile.as_deref(), encoding.jpeg_quality, output);
        }
        ImageFormat::Gif => return gif::write_still(&image.into_rgba8(), create(output)?),
        ImageFormat::Bmp | ImageFormat::WebP if alpha => image.into_rgba8().into(),
        ImageFormat::Bmp | ImageFormat::WebP => image.into_rgb8().into(),
        ImageFormat::Tiff if image.color() == ColorType::La16 => image.into_rgba16().into(),
        ImageFormat::Tiff if image.color() == ColorType::La8 => image.into_rgba8().into(),
        _ => image,
    };
    let profile = fitting_profile(profile, image.color().has_color());
    if format == ImageFormat::Tiff
        && matches!(
            image,
            DynamicImage::ImageRgba8(_) | DynamicImage::ImageRgba16(_)
        )
    {
        let mut bytes = Cursor::new(Vec::new());
        return write_tiff_with_alpha(&image, profile.as_deref(), &mut bytes)
            .and_then(|()| Ok(std::fs::write(output, bytes.into_inner())?))
            .with_context(|| format!("Could not write {}", output.display()));
    }
    if format == ImageFormat::WebP && encoding.lossy_webp {
        return write_lossy_webp(&image, profile.as_deref(), encoding.webp_quality, output);
    }

    // Some encoders write single bytes, which is much faster in memory.
    let mut bytes = Cursor::new(Vec::new());
    write_with_profile(&image, format, profile, &mut bytes)
        .and_then(|()| Ok(std::fs::write(output, bytes.into_inner())?))
        .with_context(|| format!("Could not write {}", output.display()))
}

/// `image` leaves out the tag that says that the fourth sample is alpha, and then
/// ImageMagick, GIMP and others show the picture opaque (with the colors that
/// transparent pixels hide). Everything else is as `image` writes it.
fn write_tiff_with_alpha(
    image: &DynamicImage,
    profile: Option<&[u8]>,
    out: &mut Cursor<Vec<u8>>,
) -> Result<()> {
    use tiff::encoder::{
        TiffEncoder as Tiff,
        colortype::{RGB8, RGB16},
    };
    use tiff::tags::{ExtraSamples, Tag};
    let (width, height) = (image.width(), image.height());
    let mut tiff = Tiff::new(out)?;
    macro_rules! write {
        ($color:ty, $buffer:expr) => {{
            let mut picture = tiff.new_image::<$color>(width, height)?;
            picture.extra_samples(&[ExtraSamples::UnassociatedAlpha])?;
            if let Some(profile) = profile {
                picture.encoder().write_tag(Tag::IccProfile, profile)?;
            }
            picture.write_data($buffer.as_raw())?;
        }};
    }
    match image {
        DynamicImage::ImageRgba8(buffer) => write!(RGB8, buffer),
        DynamicImage::ImageRgba16(buffer) => write!(RGB16, buffer),
        _ => bail!("Could not write the TIFF: unexpected pixels."),
    }
    Ok(())
}

/// The profile only if it describes the pixels that are written: a CMYK one
/// would make them look wrong.
fn fitting_profile(profile: Option<Vec<u8>>, color: bool) -> Option<Vec<u8>> {
    let space: &[u8] = if color { b"RGB " } else { b"GRAY" };
    profile.filter(|profile| profile.get(16..20) == Some(space))
}

/// Writes with the defaults of `write_to`, and the color profile where the
/// format can have one. A profile that does not go in is not worth failing for.
fn write_with_profile(
    image: &DynamicImage,
    format: ImageFormat,
    profile: Option<Vec<u8>>,
    bytes: &mut Cursor<Vec<u8>>,
) -> image::ImageResult<()> {
    let Some(profile) = profile else {
        return image.write_to(bytes, format);
    };
    match format {
        ImageFormat::Png => {
            let mut encoder = PngEncoder::new(bytes);
            let _ = encoder.set_icc_profile(profile);
            image.write_with_encoder(encoder)
        }
        ImageFormat::Tiff => {
            let mut encoder = TiffEncoder::new(bytes);
            let _ = encoder.set_icc_profile(profile);
            image.write_with_encoder(encoder)
        }
        ImageFormat::WebP => {
            let mut encoder = WebPEncoder::new_lossless(bytes);
            let _ = encoder.set_icc_profile(profile);
            image.write_with_encoder(encoder)
        }
        _ => image.write_to(bytes, format),
    }
}

/// Photos are lossy already, and lossless WebP would be several times larger.
fn write_lossy_webp(
    image: &DynamicImage,
    profile: Option<&[u8]>,
    quality: f32,
    output: &Path,
) -> Result<()> {
    let (width, height) = (image.width(), image.height());
    if width > MAX_WEBP_SIDE || height > MAX_WEBP_SIDE {
        bail!("The picture is too large for a WebP.");
    }
    let pixels = image.as_bytes();
    let encoder = if image.color().has_alpha() {
        webp::Encoder::from_rgba(pixels, width, height)
    } else {
        webp::Encoder::from_rgb(pixels, width, height)
    };
    let mut config = webp::WebPConfig::new().map_err(|()| anyhow!("Could not start libwebp"))?;
    config.quality = quality;
    config.thread_level = 1;
    let encoded = encode_webp_with_fallback(|method| {
        let config = webp::WebPConfig { method, ..config };
        encoder.encode_advanced(&config)
    })
    .map_err(|err| anyhow!("Could not encode the WebP: {err:?}"))?;
    let bytes = profile
        .and_then(|profile| embed_webp_profile(&encoded, profile, (width, height)))
        .unwrap_or_else(|| encoded.to_vec());
    std::fs::write(output, bytes).with_context(|| format!("Could not write {}", output.display()))
}

/// Method 1 is three times as fast as 4 for the same quality, and the file is
/// about 10% larger. On some pictures over about 20 megapixels it overflows the
/// first partition; method 2 packs those numbers tighter. Other errors stay.
fn encode_webp_with_fallback<T>(
    encode: impl Fn(i32) -> Result<T, webp::WebPEncodingError>,
) -> Result<T, webp::WebPEncodingError> {
    match encode(1) {
        Err(webp::WebPEncodingError::VP8_ENC_ERROR_PARTITION0_OVERFLOW) => encode(2),
        other => other,
    }
}

/// The most that a WebP can be wide or high.
pub(crate) const MAX_WEBP_SIDE: u32 = 16383;

/// libwebp's files cannot carry a profile. Wraps the picture in the extended
/// format, which has a chunk for it, or adds the chunk to a file that is
/// extended already (a picture with alpha). `None` when the file is neither.
fn embed_webp_profile(webp: &[u8], profile: &[u8], (width, height): (u32, u32)) -> Option<Vec<u8>> {
    let length = u32::try_from(profile.len()).ok()?;
    let mut file = Vec::with_capacity(webp.len() + profile.len() + 40);
    file.extend_from_slice(b"RIFF\0\0\0\0WEBP");
    let picture = if webp.get(12..16)? == b"VP8X" {
        // Keep the flags (alpha) and add the one for the profile.
        let header = webp.get(12..30)?;
        file.extend_from_slice(header);
        file[20] |= 0x20;
        webp.get(30..)?
    } else {
        file.extend_from_slice(b"VP8X");
        file.extend_from_slice(&10_u32.to_le_bytes());
        // Only the flag for the profile, then the size minus one as 24 bits.
        file.extend_from_slice(&[0x20, 0, 0, 0]);
        file.extend_from_slice(&(width - 1).to_le_bytes()[..3]);
        file.extend_from_slice(&(height - 1).to_le_bytes()[..3]);
        webp.get(12..)
            .filter(|picture| picture.starts_with(b"VP8 "))?
    };
    file.extend_from_slice(b"ICCP");
    file.extend_from_slice(&length.to_le_bytes());
    file.extend_from_slice(profile);
    // Chunks have an even length.
    file.resize(file.len() + profile.len() % 2, 0);
    file.extend_from_slice(picture);
    let size = u32::try_from(file.len() - 8).ok()?;
    file[4..8].copy_from_slice(&size.to_le_bytes());
    Some(file)
}

pub(crate) fn create(output: &Path) -> Result<BufWriter<File>> {
    File::create(output)
        .map(BufWriter::new)
        .with_context(|| format!("Could not create {}", output.display()))
}

/// A decoded picture with what the pixels do not say.
pub(crate) struct Source {
    pub image: DynamicImage,
    /// The ICC color profile that came with the file.
    pub profile: Option<Vec<u8>>,
    pub format: Option<ImageFormat>,
}

/// Detects the format from the contents, because downloaded images often have
/// the wrong extension, and applies the rotation that cameras store as metadata.
pub(crate) fn read_image(input: &Path) -> Result<Source> {
    read_picture(input).map_err(|err| {
        // Decoders say "failed to fill whole buffer" and the like.
        let io = |err: &(dyn std::error::Error + 'static)| match err
            .downcast_ref::<image::ImageError>()
        {
            Some(image::ImageError::IoError(io)) => Some(io.kind()),
            _ => err
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
        };
        if err
            .chain()
            .any(|cause| io(cause) == Some(ErrorKind::UnexpectedEof))
        {
            anyhow!("The file is empty or cut off.")
        } else {
            err
        }
    })
}

fn read_picture(input: &Path) -> Result<Source> {
    if std::fs::metadata(input).is_ok_and(|meta| meta.len() == 0) {
        bail!("The file is empty.");
    }
    let mut reader = ImageReader::open(input)?.with_guessed_format()?;
    // The default of 512 MB is too little for big pictures with 16 bits.
    let mut limits = Limits::default();
    limits.max_alloc = Some(4 << 30);
    reader.limits(limits);
    let format = reader.format();
    let mut decoder = reader.into_decoder()?;
    // Damaged EXIF is no reason to fail: show the picture as stored.
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    // Without the profile the colors are off, but the picture is still there.
    let profile = decoder.icc_profile().ok().flatten();
    let decoded = (format == Some(ImageFormat::WebP))
        .then(|| decode_webp(input, &decoder))
        .flatten();
    let mut image = match decoded {
        Some(image) => image,
        None => DynamicImage::from_decoder(decoder)?,
    };
    image.apply_orientation(orientation);
    Ok(Source {
        image,
        profile,
        format,
    })
}

/// The pixels of a still WebP, by libwebp, which is faster than the `image` crate and
/// makes the same. `None` for anything that needs `decoder` to say what is wrong
/// with it, or to read it: animations, damaged files, a different idea of the size.
fn decode_webp(input: &Path, decoder: &impl ImageDecoder) -> Option<DynamicImage> {
    let image = webp_decode::decode(&std::fs::read(input).ok()?)?;
    ((image.width(), image.height()) == decoder.dimensions()
        && image.color() == decoder.color_type())
    .then_some(image)
}

/// JPEG has no transparency. Dropping it would reveal the hidden color of
/// transparent pixels, which is usually black. A picture without color comes
/// out as `Luma8`, the rest as `Rgb8`.
fn flatten_on_white(image: DynamicImage) -> DynamicImage {
    let color = image.color().has_color();
    let over_white = |channel: u8, alpha: u8| {
        let (channel, alpha) = (u16::from(channel), u16::from(alpha));
        ((channel * alpha + 255 * (255 - alpha) + 127) / 255) as u8
    };
    match (color, image.color().has_alpha()) {
        (true, false) => DynamicImage::ImageRgb8(image.into_rgb8()),
        (false, false) => DynamicImage::ImageLuma8(image.into_luma8()),
        (true, true) => {
            let image = image.into_rgba8();
            DynamicImage::ImageRgb8(RgbImage::from_par_fn(
                image.width(),
                image.height(),
                |x, y| {
                    let Rgba([r, g, b, alpha]) = *image.get_pixel(x, y);
                    Rgb([r, g, b].map(|channel| over_white(channel, alpha)))
                },
            ))
        }
        (false, true) => {
            let image = image.into_luma_alpha8();
            DynamicImage::ImageLuma8(image::GrayImage::from_par_fn(
                image.width(),
                image.height(),
                |x, y| {
                    let [gray, alpha] = image.get_pixel(x, y).0;
                    image::Luma([over_white(gray, alpha)])
                },
            ))
        }
    }
}

fn write_jpeg(
    image: &DynamicImage,
    profile: Option<&[u8]>,
    quality: u8,
    output: &Path,
) -> Result<()> {
    let side = |value| u16::try_from(value).context("The picture is too large for a JPEG.");
    let (width, height) = (side(image.width())?, side(image.height())?);
    let kind = match image {
        DynamicImage::ImageLuma8(_) => jpeg_encoder::ColorType::Luma,
        DynamicImage::ImageRgb8(_) => jpeg_encoder::ColorType::Rgb,
        _ => bail!("Could not write the JPEG: unexpected pixels."),
    };
    // About three strips per thread, so that a slow one does not hold the rest.
    let block_rows = usize::from(height).div_ceil(8);
    let threads = rayon::current_num_threads();
    let strip = block_rows
        .div_ceil(threads * 3)
        .max(MIN_STRIP_BLOCK_ROWS)
        // The restart interval has 16 bits.
        .min(MAX_RESTART_INTERVAL / usize::from(width).div_ceil(8).max(1));
    encode_jpeg(
        image.as_bytes(),
        (width, height),
        kind,
        profile,
        quality,
        strip,
    )
    .and_then(|bytes| Ok(std::fs::write(output, bytes)?))
    .with_context(|| format!("Could not write {}", output.display()))
}

/// No strip is thinner than 256 pixels, or the markers cost more than they save.
const MIN_STRIP_BLOCK_ROWS: usize = 32;
const MAX_RESTART_INTERVAL: usize = 65535;

/// Encodes a JPEG in strips of `strip` rows of 8x8 blocks at once, and joins
/// them with restart markers: seven times as fast on a big picture, the same
/// pixels and size, and every decoder knows restart markers. Each strip has its
/// own coder state, so it can start from a marker. A picture that fits in one
/// strip is encoded as it is.
fn encode_jpeg(
    pixels: &[u8],
    (width, height): (u16, u16),
    kind: jpeg_encoder::ColorType,
    profile: Option<&[u8]>,
    quality: u8,
    strip: usize,
) -> Result<Vec<u8>> {
    let channels = if matches!(kind, jpeg_encoder::ColorType::Luma) {
        1
    } else {
        3
    };
    let row_bytes = usize::from(width) * channels;
    let strip_rows = strip.max(1) * 8;
    let encode = |chunk: &[u8], first: bool, interval: u16| -> Result<Vec<u8>> {
        let rows = u16::try_from(chunk.len() / row_bytes.max(1))?;
        let mut bytes = Vec::new();
        let mut encoder = jpeg_encoder::Encoder::new(&mut bytes, quality);
        // Keep the full color resolution.
        encoder.set_sampling_factor(SamplingFactor::F_1_1);
        encoder.set_restart_interval(interval);
        if let Some(profile) = profile.filter(|_| first) {
            let _ = encoder.add_icc_profile(profile);
        }
        encoder.encode(chunk, width, rows, kind)?;
        Ok(bytes)
    };
    if usize::from(height) <= strip_rows || row_bytes == 0 {
        return encode(pixels, true, 0);
    }
    // A strip has exactly this many blocks, so the encoder writes no marker
    // inside it or at its end, only the DRI segment into the header.
    let interval = u16::try_from(strip.max(1) * usize::from(width).div_ceil(8))?;
    let parts = pixels
        .par_chunks(strip_rows * row_bytes)
        .enumerate()
        .map(|(index, chunk)| encode(chunk, index == 0, interval))
        .collect::<Result<Vec<_>>>()?;
    join_strips(&parts, height)
}

/// The header of the first strip with the height of the whole picture, then the
/// data of every strip with a restart marker between two.
fn join_strips(parts: &[Vec<u8>], height: u16) -> Result<Vec<u8>> {
    let broken = || anyhow!("Could not join the JPEG strips.");
    // Where the height is in the frame header, and where the scan data starts.
    let locate = |part: &[u8]| -> Option<(Option<usize>, usize)> {
        let (mut at, mut frame) = (2, None);
        loop {
            let marker = *part.get(at + 1)?;
            let length = usize::from(u16::from_be_bytes([*part.get(at + 2)?, *part.get(at + 3)?]));
            if matches!(marker, 0xC0 | 0xC1) {
                frame = Some(at + 5);
            }
            at += 2 + length;
            if marker == 0xDA {
                return Some((frame, at));
            }
        }
    };
    let first = parts.first().ok_or_else(broken)?;
    let (frame, start) = locate(first).ok_or_else(broken)?;
    let frame = frame.ok_or_else(broken)?;
    let mut out = first.get(..start).ok_or_else(broken)?.to_vec();
    out.get_mut(frame..frame + 2)
        .ok_or_else(broken)?
        .copy_from_slice(&height.to_be_bytes());
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            out.extend_from_slice(&[0xFF, 0xD0 + ((index - 1) % 8) as u8]);
        }
        let (_, start) = locate(part).ok_or_else(broken)?;
        // Up to the end marker.
        let data = part
            .get(start..part.len().saturating_sub(2))
            .ok_or_else(broken)?;
        out.extend_from_slice(data);
    }
    out.extend_from_slice(&[0xFF, 0xD9]);
    Ok(out)
}

fn convert_audio(input: &Path, output: &Path, target: &str, job: &Job) -> Result<()> {
    let streams = matches!(target, "aac" | "m4a" | "ogg" | "wav")
        .then(|| probe(input))
        .flatten()
        .unwrap_or_default();
    let copy = streams.audio_fits(target);
    with_encoding_fallback(copy, job, |copy| {
        let mut command = ffmpeg(&[], input);
        // Ogg keeps the tags with the sound, where ffmpeg does not look for them.
        if extension_of(input) == "ogg" {
            command.args(["-map_metadata", "0:s:a:0"]);
        }
        // Cover art is a video stream. Only these formats get it right by
        // default; others fail or turn the picture into a video.
        if !matches!(target, "mp3" | "flac") {
            command.arg("-vn");
        }
        add_audio_codec(&mut command, target, copy);
        add_wav_depth(&mut command, target, &streams);
        run_ffmpeg(command, input, output, job)
    })
}

/// ffmpeg writes WAV with 16 bits unless it is told to keep more.
fn add_wav_depth(command: &mut Command, target: &str, streams: &Streams) {
    if target != "wav" {
        return;
    }
    match streams.bits {
        // ffprobe tells no bits for these.
        _ if streams.audio.starts_with("pcm_f") => command.args(["-c:a", "pcm_f32le"]),
        17..=24 => command.args(["-c:a", "pcm_s24le"]),
        25.. => command.args(["-c:a", "pcm_s32le"]),
        _ => command,
    };
}

/// Extracts the first audio stream from a video.
fn extract_audio(input: &Path, output: &Path, target: &str, job: &Job) -> Result<()> {
    let streams = probe(input).unwrap_or_default();
    let copy = target != "wav" && streams.audio_fits(target);
    with_encoding_fallback(copy, job, |copy| {
        let mut command = ffmpeg(&[], input);
        command.args(["-vn", "-map", "0:a:0"]);
        add_audio_codec(&mut command, target, copy);
        add_wav_depth(&mut command, target, &streams);
        run_ffmpeg(command, input, output, job)
    })
}

/// Copies the sound, or encodes it with layouts that the encoder takes.
fn add_audio_codec(command: &mut Command, target: &str, copy: bool) {
    if copy {
        command.args(["-c:a", "copy"]);
        return;
    }
    // Encoders reject the layouts of some files: libopus 5.1(side), ADTS 7.1.
    // Does nothing without sound.
    let layouts = match target {
        "webm" => "mono|stereo|3.0|quad|5.0|5.1|6.1|7.1",
        "aac" => "mono|stereo|3.0|4.0|5.0|5.1",
        _ => return,
    };
    command.args(["-af", &format!("aformat=channel_layouts={layouts}")]);
}

/// Some streams cannot be moved as they are. Encoding always works.
fn with_encoding_fallback(copy: bool, job: &Job, run: impl Fn(bool) -> Result<()>) -> Result<()> {
    let result = run(copy);
    if copy && result.is_err() && !job.is_cancelled() {
        return run(false);
    }
    result
}

/// These old containers lack timestamps that others need.
fn streams_complete(input: &Path) -> bool {
    !matches!(extension_of(input).as_str(), "avi" | "mpg" | "mpeg")
}

fn convert_video(input: &Path, output: &Path, target: &str, job: &Job) -> Result<()> {
    let streams = probe(input).unwrap_or_default();
    // These old containers lack timestamps that others need.
    let copy_video = streams_complete(input) && streams.video_fits(target);
    // The card's encoder only when it is free, and kept for the whole job.
    // Only where NVIDIA's own driver is loaded; elsewhere ffmpeg would fail at once.
    let nvidia = Path::new("/proc/driver/nvidia/version").exists();
    let turn = (nvidia && !copy_video && streams.card_pays_off(target))
        .then(crate::gpu::try_lock_card)
        .flatten();
    let encoder = if turn.is_some() {
        H264::Nvidia
    } else {
        H264::Processor
    };
    convert_video_on(input, output, target, job, &streams, encoder)
}

fn convert_video_on(
    input: &Path,
    output: &Path,
    target: &str,
    job: &Job,
    streams: &Streams,
    encoder: H264,
) -> Result<()> {
    let complete = streams_complete(input);
    let copy_video = complete && streams.video_fits(target);
    let copy_audio = complete && streams.audio_fits(target);

    let mut result = encode_video(
        input,
        output,
        target,
        (copy_video, copy_audio),
        (streams, encoder),
        job,
    );
    // The card can be lost, full, or too small for the picture: the processor
    // always works. `-y` overwrites what the first try left.
    if result.is_err() && encoder != H264::Processor && !job.is_cancelled() {
        job.restart();
        result = encode_video(
            input,
            output,
            target,
            (copy_video, copy_audio),
            (streams, H264::Processor),
            job,
        );
    }
    // Some streams cannot be moved as they are, or bring back parts that were cut
    // out. Encoding always works.
    let copied = copy_video || copy_audio;
    let good = || !copied || (result.is_ok() && same_length(input, output));
    if job.is_cancelled() || good() {
        return result;
    }
    encode_video(
        input,
        output,
        target,
        (false, false),
        (streams, H264::Processor),
        job,
    )
}

/// Who encodes H.264.
#[derive(Clone, Copy, PartialEq, Debug)]
enum H264 {
    /// x264: works everywhere.
    Processor,
    /// NVIDIA's encoder, for long or large videos where it is much faster.
    Nvidia,
    /// For tests: arguments that make ffmpeg fail at once.
    #[cfg(test)]
    Broken,
}

fn encode_video(
    input: &Path,
    output: &Path,
    target: &str,
    (copy_video, copy_audio): (bool, bool),
    (streams, encoder): (&Streams, H264),
    job: &Job,
) -> Result<()> {
    let mut command = ffmpeg(&[], input);
    if copy_video {
        command.args(["-c:v", "copy"]);
    } else {
        // H.264 cannot store odd sizes, and players expect 4:2:0 color in MP4.
        let crop = "crop=trunc(iw/2)*2:trunc(ih/2)*2";
        match target {
            // Real-time mode looks the same and is ten times faster.
            "webm" => {
                // VP9 keeps 10-bit and 4:4:4 pictures as they are, in profiles that
                // many players and all browsers' hardware lack, and takes half as
                // long again for them. The 8-bit picture at a higher CRF is no
                // larger and looks better; alpha stays, and so does HDR, which shows
                // bands with 8 bits.
                let deep = streams.is_deep() && !streams.hdr;
                if !streams.pixels.is_empty()
                    && !streams.hdr
                    && !streams.pixels.starts_with("yuva420p")
                    && streams.pixels != "yuv420p"
                {
                    command.args(["-vf", "format=yuv420p"]);
                }
                command.args(["-c:v", "libvpx-vp9", "-deadline", "realtime"]);
                command.args(["-cpu-used", "6", "-row-mt", "1", "-tile-columns", "6"]);
                // 32 is the default, but an old ffmpeg takes a very low bit rate instead.
                command.args(["-crf", if deep { "36" } else { "32" }, "-b:v", "0"]);
            }
            "mp4" | "mkv" => {
                let filters = match target {
                    "mp4" => format!("{crop},format=yuv420p"),
                    _ => crop.to_string(),
                };
                command.args(["-vf", &filters]);
                match encoder {
                    // One quality at about the size of x264's veryfast CRF 21: the
                    // fastest preset, because the next ones were no better.
                    H264::Nvidia => command.args([
                        "-c:v",
                        "h264_nvenc",
                        "-preset",
                        "p1",
                        "-rc",
                        "constqp",
                        "-qp",
                        "26",
                    ]),
                    // The lower CRF makes up for the quality that the preset costs.
                    H264::Processor => {
                        command.args(["-c:v", "libx264", "-preset", "veryfast", "-crf", "21"])
                    }
                    #[cfg(test)]
                    H264::Broken => command.args(["-c:v", "no_such_encoder"]),
                };
            }
            _ => {
                command.args(["-vf", crop]);
            }
        }
    }
    add_audio_codec(&mut command, target, copy_audio);
    run_ffmpeg(command, input, output, job)
}

fn same_length(one: &Path, other: &Path) -> bool {
    // Both take a while on long files.
    match rayon::join(|| media_duration(one), || media_duration(other)) {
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
    /// Bits of a sample of lossless sound, or 0.
    bits: u32,
    /// A picture without a presentation time, as in WMV and AVI: with B-frames the
    /// copy plays them in the order they are stored.
    untimed: bool,
    hdr: bool,
    width: u32,
    height: u32,
    /// Of the whole file, or 0.
    seconds: f64,
}

impl Streams {
    /// Whether the picture can move to another container without encoding it
    /// again, which is instant and keeps the quality.
    fn video_fits(&self, target: &str) -> bool {
        // Not every container stores the rotation that phones add.
        !self.rotated
            && !self.trimmed
            && !self.untimed
            && match target {
                "mp4" => self.video == "h264" && self.pixels == "yuv420p",
                "mkv" => matches!(self.video.as_str(), "h264" | "hevc" | "vp8" | "vp9" | "av1"),
                "webm" => matches!(self.video.as_str(), "vp8" | "vp9" | "av1"),
                _ => false,
            }
    }

    /// Whether the picture has more than 8 bits per color.
    fn is_deep(&self) -> bool {
        const DEEP: [&str; 10] = [
            "9le", "9be", "10le", "10be", "12le", "12be", "14le", "14be", "16le", "16be",
        ];
        DEEP.iter().any(|suffix| self.pixels.ends_with(suffix))
            || ["p010", "p012", "p016"]
                .iter()
                .any(|suffix| self.pixels.ends_with(suffix))
    }

    /// Whether NVIDIA's encoder would save time: it takes about 0.15 s to start, which
    /// a short clip never makes up, and it fails above 4096 pixels. Needs 8-bit
    /// 4:2:0 for Matroska, which is not converted there. Measured on an RTX 3060:
    /// 2 minutes of 1080p HEVC to MP4 25 s against 7.8 s, 10 s of 4K 5.6 s
    /// against 2.1 s, 10 s of 1080p 1.6 s against 0.9 s.
    fn card_pays_off(&self, target: &str) -> bool {
        const MIN_PIXEL_SECONDS: f64 = 1920.0 * 1080.0 * 4.0;
        let (width, height) = (f64::from(self.width), f64::from(self.height));
        let fits = match target {
            "mp4" => true,
            "mkv" => matches!(self.pixels.as_str(), "yuv420p" | "yuvj420p"),
            _ => false,
        };
        fits && (160.0..=4096.0).contains(&width)
            && (160.0..=4096.0).contains(&height)
            && width * height * self.seconds >= MIN_PIXEL_SECONDS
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
            "stream=index,codec_type,codec_name,pix_fmt,width,height,color_transfer\
             ,bits_per_raw_sample\
             :stream_side_data=rotation:stream_disposition=attached_pic\
             :packet=codec_type,stream_index,pts_time:format=duration",
        )
        .arg(input)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    parse_streams(&output.stdout)
}

/// With several streams of a kind ffmpeg prefers the best one, so only copy when
/// there is no choice. Cover art does not count: it is never the main video.
fn parse_streams(json: &[u8]) -> Option<Streams> {
    let json: serde_json::Value = serde_json::from_slice(json).ok()?;
    let only = |kind: &str| {
        let mut found = json["streams"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|stream| stream["codec_type"] == kind)
            .filter(|stream| stream["disposition"]["attached_pic"] != 1);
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
        bits: text(audio, "bits_per_raw_sample").parse().unwrap_or(0),
        untimed: json["packets"]
            .as_array()
            .into_iter()
            .flatten()
            // Not the cover art, which has no times.
            .filter(|packet| {
                packet["codec_type"] == "video"
                    && video.is_none_or(|video| {
                        video["index"].is_null() || video["index"] == packet["stream_index"]
                    })
            })
            .any(|packet| {
                packet["pts_time"]
                    .as_str()
                    .is_none_or(|time| time.parse::<f64>().is_err())
            }),
        hdr: is_hdr_transfer(video.and_then(|video| video["color_transfer"].as_str())),
        width: video
            .and_then(|video| video["width"].as_u64())
            .map_or(0, |v| v as u32),
        height: video
            .and_then(|video| video["height"].as_u64())
            .map_or(0, |v| v as u32),
        seconds: json["format"]["duration"]
            .as_str()
            .and_then(|seconds| seconds.parse().ok())
            .unwrap_or(0.0),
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
    let hdr = is_hdr(input);
    let mut frames = gif_frames(input, options, hdr, job);
    // Not every ffmpeg has zscale. Washed-out colors beat no GIF.
    if hdr && frames.is_err() && !job.is_cancelled() {
        frames = gif_frames(input, options, false, job);
    }
    let (size, frames) = frames?;
    gif::write_clip(size, frames, options.gif_fps.clamp(1, 100), create(output)?)?;
    job.report(1.0);
    Ok(())
}

type Frames = ((u32, u32), Vec<Vec<u8>>);

/// The pictures of the clip as 8-bit RGB. With `tonemap` the brightness of HDR
/// is squeezed into what screens show.
fn gif_frames(input: &Path, options: ConvertOptions, tonemap: bool, job: &Job) -> Result<Frames> {
    let fps = options.gif_fps.clamp(1, 100);
    let width = options.gif_width.max(2);
    let seconds = options.gif_seconds.max(1);
    // Small videos keep their size. Pixels that are not square (DVD) are
    // stretched to how the picture is shown. Shrinking comes first, because
    // tone mapping is slow. 10-bit pictures would come out as 16-bit PPM.
    let mut filter = format!(
        "fps={fps},scale=w='round(min({width},iw*sar))':h='max(1,round(ow/dar))':flags=lanczos"
    );
    if tonemap {
        filter.push_str(
            ",zscale=t=linear:npl=100,format=gbrpf32le,tonemap=hable:desat=0,\
             zscale=p=bt709:t=bt709:m=bt709",
        );
    }
    filter.push_str(",format=rgb24");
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
    }))
    .map_err(
        |err| match err.to_string().contains("does not contain any stream") {
            true => anyhow!("The video has no picture."),
            false => err,
        },
    )?;
    if frames.is_empty() {
        bail!("The video has no picture.");
    }
    Ok((size, frames))
}

/// Whether the picture is HDR (PQ or HLG), which looks washed out without tone
/// mapping. False when ffprobe is unavailable.
fn is_hdr(input: &Path) -> bool {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v", "-of", "json"])
        .args([
            "-show_entries",
            "stream=color_transfer:stream_disposition=attached_pic",
        ])
        .arg(input)
        .stderr(Stdio::null())
        .output();
    output.is_ok_and(|output| parse_hdr(&output.stdout))
}

/// The first video that is not cover art decides.
fn parse_hdr(json: &[u8]) -> bool {
    let json: serde_json::Value = serde_json::from_slice(json).unwrap_or_default();
    let main = json["streams"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|stream| stream["disposition"]["attached_pic"] != 1);
    let transfer = main.and_then(|stream| stream["color_transfer"].as_str());
    is_hdr_transfer(transfer)
}

fn is_hdr_transfer(transfer: Option<&str>) -> bool {
    matches!(transfer, Some("smpte2084" | "arib-std-b67"))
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
pub(crate) fn ffmpeg(input_options: &[&str], input: &Path) -> Command {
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
pub(crate) fn ffmpeg_error(errors: &str) -> String {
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
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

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
    fn keeps_ogg_tags_and_more_than_16_bits() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let dir = temp_dir("tags-and-bits");
        let make = |args: &[&str], name: &str| {
            let path = dir.join(name);
            let made = Command::new("ffmpeg")
                .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i", "sine=d=1"])
                .args(args)
                .arg(&path)
                .status();
            assert!(made.unwrap().success());
            path
        };
        let value = |path: &Path, entry: &str| {
            let output = Command::new("ffprobe")
                .args(["-v", "error", "-of", "default=nw=1:nk=1", "-show_entries"])
                .arg(entry)
                .arg(path)
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        let convert = |input: &Path, name: &str| {
            let output = dir.join(name);
            convert_file(input, &output, ConvertOptions::default(), &Job::default()).unwrap();
            output
        };

        let ogg = make(&["-metadata", "title=Song", "-c:a", "libopus"], "a.ogg");
        let mp3 = convert(&ogg, "a.mp3");
        assert_eq!(value(&mp3, "format_tags=title"), "Song");

        let flac = make(
            &["-sample_fmt", "s32", "-bits_per_raw_sample", "24"],
            "b.flac",
        );
        let wav = convert(&flac, "b.wav");
        assert_eq!(value(&wav, "stream=codec_name"), "pcm_s24le");
        let film = make(&["-c:a", "pcm_f32le"], "c.mov");
        let wav = convert(&film, "c.wav");
        assert_eq!(value(&wav, "stream=codec_name"), "pcm_f32le");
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
    fn reserved_outputs_are_new_and_exist_empty() {
        let dir = temp_dir("unique");
        let input = dir.join("photo.png");
        fs::write(&input, b"x").unwrap();

        assert_eq!(
            reserve_output(&input, "jpg", None).unwrap(),
            dir.join("photo.jpg")
        );
        assert_eq!(fs::metadata(dir.join("photo.jpg")).unwrap().len(), 0);
        assert_eq!(
            reserve_output(&input, "jpg", None).unwrap(),
            dir.join("photo_converted.jpg")
        );
        // A dangling link is not free.
        std::os::unix::fs::symlink("nowhere", dir.join("photo_converted-1.jpg")).unwrap();
        assert_eq!(
            reserve_output(&input, "jpg", None).unwrap(),
            dir.join("photo_converted-2.jpg")
        );
        // The same extension never gets the plain name.
        assert_eq!(
            reserve_output(&input, "png", None).unwrap(),
            dir.join("photo_converted.png")
        );

        // Upscaled files always have the suffix, and count on from it.
        let next = |ext| reserve_output(&input, ext, Some("_upscaled-2x")).unwrap();
        assert_eq!(next("png"), dir.join("photo_upscaled-2x.png"));
        assert_eq!(next("png"), dir.join("photo_upscaled-2x-1.png"));
        assert_eq!(next("jpg"), dir.join("photo_upscaled-2x.jpg"));

        let odd = dir.join(OsString::from_vec(b"caf\xe9.png".to_vec()));
        fs::write(&odd, b"x").unwrap();
        let reserved = reserve_output(&odd, "jpg", None).unwrap();
        assert_eq!(reserved.file_name().unwrap().as_bytes(), b"caf\xe9.jpg");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelled_conversions_leave_no_file() {
        let dir = temp_dir("cancelled");
        let (input, output) = (dir.join("in.png"), dir.join("out.jpg"));
        image::RgbaImage::new(4, 4).save(&input).unwrap();
        let job = Job::default();
        job.cancel();
        let err = convert_file(&input, &output, ConvertOptions::default(), &job).unwrap_err();
        assert_eq!(err.to_string(), "Cancelled");
        assert!(!output.exists());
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

    /// The channel count of the first audio stream, or 0 without sound.
    fn channels(path: &Path) -> u32 {
        let output = Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "a:0"])
            .args(["-show_entries", "stream=channels", "-of", "csv=p=0"])
            .arg(path)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap_or(0)
    }

    #[test]
    fn webm_takes_audio_layouts_that_opus_rejects() {
        let dir = temp_dir("webm-audio");
        let video = dir.join("surround.mkv");
        if !ffmpeg_makes(
            "-f lavfi -i testsrc=d=1:s=64x64 -f lavfi \
             -i anoisesrc=d=1:r=48000,pan=5.1(side)|c0=c0|c1=c0|c2=c0|c3=c0|c4=c0|c5=c0 \
             -c:v ffv1 -c:a ac3",
            &video,
        ) {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let output = dir.join("surround.webm");
        convert(&video, &output).unwrap();
        assert_eq!(channels(&output), 6);

        let silent = dir.join("silent.mkv");
        assert!(ffmpeg_makes(
            "-f lavfi -i testsrc=d=1:s=64x64 -c:v ffv1",
            &silent
        ));
        convert(&silent, &dir.join("silent.webm")).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cover_art_is_not_a_second_video() {
        let json = br#"{"streams": [
            {"codec_type": "video", "codec_name": "h264", "pix_fmt": "yuv420p",
             "disposition": {"attached_pic": 0}},
            {"codec_type": "video", "codec_name": "mjpeg", "pix_fmt": "yuvj420p",
             "disposition": {"attached_pic": 1}}]}"#;
        let streams = parse_streams(json).unwrap();
        assert_eq!(streams.video, "h264");
        assert!(streams.video_fits("mkv"));

        let two = br#"{"streams": [
            {"codec_type": "video", "codec_name": "h264", "disposition": {"attached_pic": 0}},
            {"codec_type": "video", "codec_name": "h264", "disposition": {"attached_pic": 0}}]}"#;
        assert_eq!(parse_streams(two).unwrap(), Streams::default());
    }

    /// The pixel format and the first video of a file, as ffprobe reports them.
    fn pixels_and_codec(path: &Path) -> (String, String) {
        let output = Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v:0"])
            .args([
                "-show_entries",
                "stream=codec_name,pix_fmt",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        let (codec, pixels) = text.trim().split_once(',').unwrap_or_default();
        (codec.to_string(), pixels.to_string())
    }

    #[test]
    fn a_picture_without_times_is_not_copied() {
        let json = br#"{"packets": [{"codec_type": "video", "pts_time": "N/A"}],
            "streams": [{"codec_type": "video", "codec_name": "h264", "pix_fmt": "yuv420p"}]}"#;
        let streams = parse_streams(json).unwrap();
        assert!(streams.untimed && !streams.video_fits("mkv") && !streams.video_fits("mp4"));
        let timed = br#"{"packets": [{"codec_type": "video", "pts_time": "0.000000"},
            {"codec_type": "audio", "pts_time": "N/A"}],
            "streams": [{"codec_type": "video", "codec_name": "h264", "pix_fmt": "yuv420p"}]}"#;
        assert!(parse_streams(timed).unwrap().video_fits("mp4"));

        // H.264 with B-frames in WMV: the copy came out with the pictures in the
        // order of the file (VMAF 49 against 92 when encoded).
        let dir = temp_dir("untimed");
        let video = dir.join("bframes.wmv");
        if !ffmpeg_makes(
            "-f lavfi -i testsrc2=d=2:s=320x240:r=25 -c:v libx264 -bf 3 -pix_fmt yuv420p",
            &video,
        ) {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let streams = probe(&video).unwrap();
        assert!(streams.untimed && !streams.video_fits("mp4"), "{streams:?}");
        convert(&video, &dir.join("bframes.mp4")).unwrap();
        let output = dir.join("bframes.mp4");
        let order = Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v", "-show_entries"])
            .args(["packet=pts_time,dts_time", "-of", "csv=p=0"])
            .arg(&output)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&order.stdout);
        // Encoded again, so the pictures are reordered: some picture shows later
        // than it is decoded.
        assert!(
            text.lines().any(|line| {
                let (pts, dts) = line.split_once(',').unwrap_or_default();
                pts.parse::<f64>().unwrap_or(0.0) > dts.parse::<f64>().unwrap_or(0.0) + 0.001
            }),
            "{text}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_card_is_for_long_or_large_videos() {
        let video = |pixels: &str, (width, height): (u32, u32), seconds| Streams {
            pixels: pixels.into(),
            width,
            height,
            seconds,
            ..Streams::default()
        };
        assert!(video("yuv420p", (1920, 1080), 10.0).card_pays_off("mp4"));
        assert!(video("yuv420p", (3840, 2160), 3.0).card_pays_off("mkv"));
        // Start-up costs more than it saves.
        assert!(!video("yuv420p", (1920, 1080), 2.0).card_pays_off("mp4"));
        assert!(!video("yuv420p", (1280, 720), 3.0).card_pays_off("mp4"));
        // Unknown length, too large for the encoder, not 8-bit 4:2:0 in Matroska,
        // WebM.
        assert!(!video("yuv420p", (1920, 1080), 0.0).card_pays_off("mp4"));
        assert!(!video("yuv420p", (7680, 4320), 60.0).card_pays_off("mp4"));
        assert!(!video("yuv420p10le", (1920, 1080), 60.0).card_pays_off("mkv"));
        assert!(video("yuv420p10le", (1920, 1080), 60.0).card_pays_off("mp4"));
        assert!(!video("yuv420p", (1920, 1080), 60.0).card_pays_off("webm"));
    }

    #[test]
    fn a_failing_card_falls_back_to_the_processor() {
        let dir = temp_dir("card-fallback");
        let video = dir.join("in.mkv");
        if !ffmpeg_makes(
            "-f lavfi -i testsrc2=d=1:s=320x240:r=25 -c:v mpeg4 -q:v 3",
            &video,
        ) {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let streams = probe(&video).unwrap();
        for target in ["mp4", "mkv"] {
            let output = dir.join(format!("out.{target}"));
            convert_video_on(
                &video,
                &output,
                target,
                &Job::default(),
                &streams,
                H264::Broken,
            )
            .unwrap();
            assert_eq!(pixels_and_codec(&output).0, "h264");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Only where the card's encoder works; otherwise there is nothing to test.
    #[test]
    fn the_cards_encoder_makes_h264() {
        let dir = temp_dir("card-encoder");
        let video = dir.join("in.mkv");
        if !Path::new("/proc/driver/nvidia/version").exists()
            || !ffmpeg_makes(
                "-f lavfi -i testsrc2=d=1:s=640x360:r=25 -c:v h264_nvenc -pix_fmt yuv420p",
                &dir.join("probe.mp4"),
            )
            || !ffmpeg_makes(
                "-f lavfi -i testsrc2=d=1:s=640x360:r=25 -c:v mpeg4 -q:v 3",
                &video,
            )
        {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let streams = probe(&video).unwrap();
        for target in ["mp4", "mkv"] {
            let output = dir.join(format!("out.{target}"));
            convert_video_on(
                &video,
                &output,
                target,
                &Job::default(),
                &streams,
                H264::Nvidia,
            )
            .unwrap();
            assert_eq!(
                pixels_and_codec(&output),
                ("h264".to_string(), "yuv420p".to_string())
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn webm_is_8_bit_where_the_source_is_not() {
        let dir = temp_dir("webm-bits");
        let video = dir.join("deep.mkv");
        if !ffmpeg_makes(
            "-f lavfi -i testsrc2=d=1:s=160x120:r=25 -c:v libx265 -pix_fmt yuv420p10le",
            &video,
        ) {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        assert!(probe(&video).unwrap().is_deep());
        convert(&video, &dir.join("deep.webm")).unwrap();
        assert_eq!(
            pixels_and_codec(&dir.join("deep.webm")),
            ("vp9".to_string(), "yuv420p".to_string())
        );
        // HDR keeps its 10 bits.
        let hdr = dir.join("hdr.mkv");
        if ffmpeg_makes(
            "-f lavfi -i testsrc2=d=1:s=160x120:r=25 -vf setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc -c:v libx265 -pix_fmt yuv420p10le",
            &hdr,
        ) && probe(&hdr).unwrap().hdr
        {
            convert(&hdr, &dir.join("hdr.webm")).unwrap();
            assert_eq!(pixels_and_codec(&dir.join("hdr.webm")).1, "yuv420p10le");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn videos_with_a_thumbnail_are_copied() {
        let dir = temp_dir("thumbnail");
        let video = dir.join("thumb.mp4");
        if !ffmpeg_makes(
            "-f lavfi -i testsrc=d=1:s=160x120 -f lavfi -i color=s=33x33:d=0.04 -map 0 -map 1 \
             -c:v:0 libx264 -pix_fmt:v:0 yuv420p -c:v:1 mjpeg -disposition:v:1 attached_pic",
            &video,
        ) {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let streams = probe(&video).unwrap();
        assert_eq!(streams.video, "h264");
        assert!(streams.video_fits("mkv"));
        convert(&video, &dir.join("thumb.mkv")).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gifs_have_the_proportions_that_are_shown() {
        let dir = temp_dir("gif-sar");
        let video = dir.join("dvd.mkv");
        if !ffmpeg_makes(
            "-f lavfi -i testsrc=d=0.5:s=720x576 -vf setsar=64/45 -c:v ffv1",
            &video,
        ) {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let output = dir.join("dvd.gif");
        convert(&video, &output).unwrap();
        assert_eq!(image::open(&output).unwrap().dimensions(), (480, 270));

        let wide = dir.join("wide.mkv");
        assert!(ffmpeg_makes(
            "-f lavfi -i testsrc=d=0.5:s=1000x400 -c:v ffv1",
            &wide
        ));
        convert(&wide, &dir.join("wide.gif")).unwrap();
        assert_eq!(
            image::open(dir.join("wide.gif")).unwrap().dimensions(),
            (480, 192)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A stand-in for a real profile: only the size and the color space count.
    fn fake_profile() -> Vec<u8> {
        let mut profile: Vec<u8> = (0..200).map(|n| n as u8).collect();
        profile[16..20].copy_from_slice(b"RGB ");
        profile
    }

    fn profile_of(path: &Path) -> Option<Vec<u8>> {
        let mut decoder = ImageReader::open(path)
            .unwrap()
            .with_guessed_format()
            .unwrap()
            .into_decoder()
            .unwrap();
        decoder.icc_profile().unwrap()
    }

    /// Pseudo-random pixels, which a lossless format cannot shrink.
    fn noise(width: u32, height: u32) -> image::RgbImage {
        let mut state = 12345_u32;
        image::RgbImage::from_fn(width, height, |_, _| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            Rgb([(state >> 8) as u8, (state >> 16) as u8, (state >> 24) as u8])
        })
    }

    fn save_with_profile(image: &image::RgbImage, profile: &[u8], path: &Path) {
        let mut bytes = Cursor::new(Vec::new());
        let mut encoder = PngEncoder::new(&mut bytes);
        encoder.set_icc_profile(profile.to_vec()).unwrap();
        DynamicImage::from(image.clone())
            .write_with_encoder(encoder)
            .unwrap();
        fs::write(path, bytes.into_inner()).unwrap();
    }

    #[test]
    fn color_profiles_survive_every_format() {
        let dir = temp_dir("profile");
        let profile = fake_profile();
        let mut path = dir.join("a.png");
        save_with_profile(&noise(48, 40), &profile, &path);
        for target in ["jpg", "webp", "png"] {
            let next = dir.join(format!("b.{target}"));
            convert(&path, &next).unwrap();
            assert_eq!(profile_of(&next).as_ref(), Some(&profile), "{target}");
            assert_eq!(image::open(&next).unwrap().dimensions(), (48, 40));
            // Keep the chain going from the file that was just written.
            let kept = dir.join(format!("c.{target}"));
            fs::rename(&next, &kept).unwrap();
            path = kept;
        }
        // The TIFF decoder does not return profiles, so look into the file.
        let tiff = dir.join("d.tiff");
        convert(&path, &tiff).unwrap();
        let bytes = fs::read(&tiff).unwrap();
        assert!(bytes.windows(profile.len()).any(|part| part == profile));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn profiles_of_other_color_spaces_are_dropped() {
        let dir = temp_dir("cmyk-profile");
        let mut profile = fake_profile();
        profile[16..20].copy_from_slice(b"CMYK");
        let (input, output) = (dir.join("a.png"), dir.join("a.jpg"));
        save_with_profile(&noise(8, 8), &profile, &input);
        convert(&input, &output).unwrap();
        assert_eq!(profile_of(&output), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn photos_become_lossy_webp_but_other_pictures_stay_lossless() {
        let dir = temp_dir("lossy-webp");
        let profile = fake_profile();
        let (png, jpg) = (dir.join("n.png"), dir.join("n.jpg"));
        save_with_profile(&noise(96, 64), &profile, &png);
        convert(&png, &jpg).unwrap();

        let (lossy, lossless) = (dir.join("lossy.webp"), dir.join("lossless.webp"));
        convert(&jpg, &lossy).unwrap();
        convert(&png, &lossless).unwrap();
        assert!(fs::metadata(&lossy).unwrap().len() < fs::metadata(&lossless).unwrap().len());
        assert_eq!(image::open(&lossy).unwrap().dimensions(), (96, 64));
        assert_eq!(profile_of(&lossy), Some(profile));
        // Without a profile the file stays as encoded.
        let plain = dir.join("plain.jpg");
        DynamicImage::from(noise(16, 16)).save(&plain).unwrap();
        convert(&plain, &dir.join("plain.webp")).unwrap();
        assert_eq!(profile_of(&dir.join("plain.webp")), None);
        assert_eq!(
            image::open(dir.join("plain.webp")).unwrap().dimensions(),
            (16, 16)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lossless_webps_are_refused_one_pixel_later() {
        let dir = temp_dir("huge-lossless-webp");
        let (input, output) = (dir.join("wide.png"), dir.join("wide.webp"));
        DynamicImage::new_rgb8(16384, 1).save(&input).unwrap();
        convert(&input, &output).unwrap();
        // The `image` crate cannot read 16384 pixels of its own, libwebp can.
        let decoded = crate::webp_decode::decode(&fs::read(&output).unwrap()).unwrap();
        assert_eq!(decoded.dimensions(), (16384, 1));
        DynamicImage::new_rgb8(16385, 1).save(&input).unwrap();
        let err = convert(&input, &output).unwrap_err();
        assert_eq!(err.to_string(), "The picture is too large for a WebP.");
        assert!(!output.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn transparent_tiffs_say_that_the_fourth_sample_is_alpha() {
        use tiff::decoder::Decoder;
        use tiff::tags::Tag;
        let dir = temp_dir("tiff-alpha");
        let profile = fake_profile();
        for (name, bits16) in [("a8.png", false), ("a16.png", true)] {
            let input = dir.join(name);
            if bits16 {
                let image = image::ImageBuffer::from_fn(9, 7, |x, y| {
                    Rgba([x as u16 * 7000, y as u16 * 9000, 500, 20_000])
                });
                DynamicImage::ImageRgba16(image).save(&input).unwrap();
            } else {
                let image = image::RgbaImage::from_fn(9, 7, |x, y| {
                    Rgba([x as u8 * 20, y as u8 * 30, 5, 99])
                });
                DynamicImage::ImageRgba8(image).save(&input).unwrap();
            }
            let output = dir.join(format!("{name}.tiff"));
            convert(&input, &output).unwrap();
            let mut decoder = Decoder::new(File::open(&output).unwrap()).unwrap();
            // 2: unassociated alpha. Without the tag, other programs show the picture opaque.
            assert_eq!(
                decoder.get_tag_u16_vec(Tag::ExtraSamples).unwrap(),
                [2],
                "{name}"
            );
            let (before, after) = (image::open(&input).unwrap(), image::open(&output).unwrap());
            assert_eq!(before.color(), after.color(), "{name}");
            assert_eq!(before.as_bytes(), after.as_bytes(), "{name}");
        }
        // And the color profile still goes in.
        let input = dir.join("profile.png");
        let image = image::RgbaImage::from_fn(8, 8, |x, y| Rgba([x as u8, y as u8, 1, 128]));
        let mut encoder = PngEncoder::new(File::create(&input).unwrap());
        encoder.set_icc_profile(profile.clone()).unwrap();
        image.write_with_encoder(encoder).unwrap();
        let output = dir.join("profile.tiff");
        convert(&input, &output).unwrap();
        let bytes = fs::read(&output).unwrap();
        assert!(bytes.windows(profile.len()).any(|part| part == profile));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_and_cut_off_pictures_say_so_and_leave_nothing() {
        let dir = temp_dir("cut-off");
        for target in ["png", "jpg", "webp", "bmp", "gif", "tiff"] {
            noise(64, 48)
                .save(dir.join(format!("whole.{target}")))
                .unwrap();
            let bytes = fs::read(dir.join(format!("whole.{target}"))).unwrap();
            for (label, content) in [("empty", &bytes[..0]), ("half", &bytes[..bytes.len() / 2])] {
                let input = dir.join(format!("{label}.{target}"));
                fs::write(&input, content).unwrap();
                let output = dir.join(format!("{label}-{target}.out.png"));
                // JPEG and TIFF show what there is of a cut-off picture, so only say that
                // nothing is left behind when it is an error.
                match convert(&input, &output) {
                    Ok(()) => assert!(label == "half", "{target}"),
                    Err(err) => {
                        assert!(!output.exists(), "{label} {target}");
                        if label == "empty" {
                            assert!(err.to_string().contains("empty"), "{target}: {err:#}");
                        }
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn too_large_webps_are_refused() {
        let dir = temp_dir("huge-webp");
        let (input, output) = (dir.join("wide.jpg"), dir.join("wide.webp"));
        DynamicImage::new_rgb8(16384, 1).save(&input).unwrap();
        let err = convert(&input, &output).unwrap_err();
        assert_eq!(err.to_string(), "The picture is too large for a WebP.");
        assert!(!output.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    const HLG: &str = "setparams=color_trc=arib-std-b67:colorspace=bt2020nc:color_primaries=bt2020";

    #[test]
    fn ten_bit_and_hdr_videos_become_gifs() {
        let dir = temp_dir("gif-bits");
        let ten = dir.join("ten.mkv");
        if !ffmpeg_makes(
            "-f lavfi -i testsrc=d=0.5:s=64x48 -pix_fmt yuv420p10le -c:v ffv1",
            &ten,
        ) {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        convert(&ten, &dir.join("ten.gif")).unwrap();
        assert_eq!(
            image::open(dir.join("ten.gif")).unwrap().dimensions(),
            (64, 48)
        );

        let hdr = dir.join("hdr.mkv");
        assert!(ffmpeg_makes(
            &format!("-f lavfi -i testsrc=d=0.5:s=64x48 -vf {HLG} -pix_fmt yuv420p10le -c:v ffv1"),
            &hdr
        ));
        assert!(is_hdr(&hdr));
        assert!(!is_hdr(&ten));
        // Works with and without zscale: the plain filter is the fallback.
        convert(&hdr, &dir.join("hdr.gif")).unwrap();
        assert_eq!(
            image::open(dir.join("hdr.gif")).unwrap().dimensions(),
            (64, 48)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tone_mapping_darkens_bright_hdr_pictures() {
        let has_zscale = Command::new("ffmpeg")
            .args(["-hide_banner", "-filters"])
            .output()
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("zscale"));
        if !has_zscale {
            return;
        }
        let dir = temp_dir("tonemap");
        let hdr = dir.join("hdr.mkv");
        // HLG white is far brighter than what a screen shows as 75% grey.
        if !ffmpeg_makes(
            &format!(
                "-f lavfi -i color=c=0xc0c0c0:s=32x32:d=0.5 -vf {HLG} -pix_fmt yuv420p10le -c:v ffv1"
            ),
            &hdr,
        ) {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let tone = gif_frames(&hdr, ConvertOptions::default(), true, &Job::default()).unwrap();
        let plain = gif_frames(&hdr, ConvertOptions::default(), false, &Job::default()).unwrap();
        assert_eq!(tone.0, (32, 32));
        assert_ne!(tone.1[0][..3], plain.1[0][..3]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn finds_hdr_by_the_transfer_of_the_main_picture() {
        let cover_first = br#"{"streams": [
            {"color_transfer": "bt709", "disposition": {"attached_pic": 1}},
            {"color_transfer": "arib-std-b67", "disposition": {"attached_pic": 0}}]}"#;
        assert!(parse_hdr(cover_first));
        let pq = br#"{"streams": [{"color_transfer": "smpte2084"}]}"#;
        assert!(parse_hdr(pq));
        let sdr = br#"{"streams": [{"color_transfer": "bt709"}, {"color_transfer": "smpte2084"}]}"#;
        assert!(!parse_hdr(sdr));
        assert!(!parse_hdr(b"{}") && !parse_hdr(b""));
    }

    #[test]
    fn surround_sound_becomes_aac_and_pictureless_files_say_so() {
        let dir = temp_dir("aac-71");
        let song = dir.join("seven.flac");
        if !ffmpeg_makes(
            "-f lavfi -i anoisesrc=d=1:r=48000,pan=7.1|c0=c0|c1=c0|c2=c0|c3=c0|c4=c0|c5=c0|c6=c0|c7=c0",
            &song,
        ) {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        convert(&song, &dir.join("seven.aac")).unwrap();

        let sound = dir.join("sound.mp4");
        assert!(ffmpeg_makes("-f lavfi -i sine=d=1 -c:a aac", &sound));
        let err = convert(&sound, &dir.join("sound.gif")).unwrap_err();
        assert_eq!(err.to_string(), "The video has no picture.");
        let err = convert(&dir.join("seven.aac"), &dir.join("x.mp3")).err();
        assert!(err.is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_copies_are_encoded_instead() {
        let calls = std::cell::RefCell::new(Vec::new());
        let attempt = |copy: bool| {
            calls.borrow_mut().push(copy);
            if copy { bail!("cannot copy") } else { Ok(()) }
        };
        with_encoding_fallback(true, &Job::default(), attempt).unwrap();
        assert_eq!(*calls.borrow(), [true, false]);

        let job = Job::default();
        job.cancel();
        calls.borrow_mut().clear();
        assert!(with_encoding_fallback(true, &job, attempt).is_err());
        assert_eq!(*calls.borrow(), [true]);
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

    #[test]
    fn upscaled_names_and_limits_follow_the_kind_of_file() {
        let extension = |name: &str| upscaled_extension(Path::new(name));
        assert_eq!(extension("a.JPG"), "jpg");
        assert_eq!(extension("a.tif"), "tif");
        assert_eq!(extension("a.webm"), "mkv");
        assert_eq!(extension("a.MKV"), "mkv");
        assert_eq!(extension("a.avi"), "mp4");
        assert_eq!(extension("a.mov"), "mp4");
        assert_eq!(extension("a.mp3"), "");
        let limit = |name: &str, size, scale| upscale_limit(Path::new(name), size, scale);
        assert_eq!(limit("a.png", (4000, 3000), Scale::Four), Ok(()));
        assert_eq!(
            limit("a.jpg", (20000, 10), Scale::Four),
            Err("The result would be too large for a JPEG.".into())
        );
        assert_eq!(limit("a.jpg", (20000, 10), Scale::Two), Ok(()));
        assert_eq!(
            limit("a.mp4", (2049, 100), Scale::Four),
            Err("The result would be larger than 8K.".into())
        );
        assert_eq!(limit("a.mp4", (2048, 100), Scale::Four), Ok(()));
        assert_eq!(limit("a.txt", (1, 1), Scale::Four), Ok(()));
    }

    fn encoding(lossy_webp: bool) -> Encoding {
        Encoding {
            jpeg_quality: 90,
            webp_quality: 80.0,
            lossy_webp,
        }
    }

    #[test]
    fn gray_pictures_become_gray_jpegs_with_a_gray_profile() {
        let dir = temp_dir("gray-jpeg");
        let mut gray = fake_profile();
        gray[16..20].copy_from_slice(b"GRAY");
        let output = dir.join("gray.jpg");
        let picture = image::GrayImage::from_fn(20, 12, |x, y| image::Luma([(x * 9 + y) as u8]));
        let write = |image: DynamicImage, profile: &[u8]| {
            write_image(
                image,
                Some(profile.to_vec()),
                ImageFormat::Jpeg,
                encoding(false),
                &output,
            )
            .unwrap();
        };
        write(DynamicImage::ImageLuma8(picture.clone()), &gray);
        assert_eq!(image::open(&output).unwrap().color(), ColorType::L8);
        assert_eq!(profile_of(&output), Some(gray.clone()));
        // Transparent gray is flattened on white, and stays gray.
        let transparent = image::GrayAlphaImage::from_pixel(8, 8, image::LumaA([10, 0]));
        write(DynamicImage::ImageLumaA8(transparent), &gray);
        let flat = image::open(&output).unwrap();
        assert_eq!(flat.color(), ColorType::L8);
        assert!(flat.to_luma8().pixels().all(|pixel| pixel.0[0] > 250));
        // A color picture does not get a gray profile.
        write(DynamicImage::ImageRgb8(noise(8, 8)), &gray);
        assert_eq!(image::open(&output).unwrap().color(), ColorType::Rgb8);
        assert_eq!(profile_of(&output), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn strips_joined_with_restart_markers_decode_like_one_piece() {
        let profile = fake_profile();
        let decode = |bytes: &[u8]| image::load_from_memory(bytes).unwrap();
        let count =
            |bytes: &[u8], part: &[u8]| bytes.windows(part.len()).filter(|w| *w == part).count();
        let rgb = DynamicImage::ImageRgb8(noise(203, 181));
        let gray = DynamicImage::ImageLuma8(rgb.to_luma8());
        for (picture, kind) in [
            (rgb, jpeg_encoder::ColorType::Rgb),
            (gray, jpeg_encoder::ColorType::Luma),
        ] {
            let encode = |strip| {
                encode_jpeg(
                    picture.as_bytes(),
                    (203, 181),
                    kind,
                    Some(&profile),
                    85,
                    strip,
                )
                .unwrap()
            };
            let whole = encode(100);
            // No restart interval: encoded as it is.
            assert!(!whole.windows(2).any(|pair| pair == [0xFF, 0xDD]));
            for strip in [1, 2] {
                let joined = encode(strip);
                let (one, other) = (decode(&whole), decode(&joined));
                assert_eq!((other.width(), other.height()), (203, 181));
                assert_eq!(one.as_bytes(), other.as_bytes(), "strip {strip}");
                assert_eq!(count(&joined, b"ICC_PROFILE"), 1);
                assert_eq!(count(&joined, &profile), 1);
                // One marker between two strips, 23 or 12 strips in all.
                let markers = (0..8_u8)
                    .map(|n| count(&joined, &[0xFF, 0xD0 + n]))
                    .sum::<usize>();
                assert_eq!(markers, 181_usize.div_ceil(8).div_ceil(strip) - 1);
                assert!(joined.ends_with(&[0xFF, 0xD9]));
            }
        }
    }

    #[test]
    fn broken_strips_are_an_error_and_not_a_panic() {
        assert!(join_strips(&[], 10).is_err());
        assert!(join_strips(&[vec![0xFF, 0xD8, 0xFF]], 10).is_err());
        // A scan that is never reached.
        assert!(join_strips(&[vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 2]], 10).is_err());
    }

    #[test]
    fn lossy_webp_goes_to_method_2_only_when_the_first_partition_overflows() {
        use std::cell::RefCell;
        use webp::WebPEncodingError::{
            VP8_ENC_ERROR_OUT_OF_MEMORY, VP8_ENC_ERROR_PARTITION0_OVERFLOW,
        };
        let calls = RefCell::new(Vec::new());
        let run = |results: [Result<&'static str, webp::WebPEncodingError>; 2]| {
            calls.borrow_mut().clear();
            let result = encode_webp_with_fallback(|method| {
                calls.borrow_mut().push(method);
                results[calls.borrow().len() - 1]
            });
            (result, calls.borrow().clone())
        };
        let (result, methods) = run([Err(VP8_ENC_ERROR_PARTITION0_OVERFLOW), Ok("two")]);
        assert_eq!((result, methods), (Ok("two"), vec![1, 2]));
        let (result, methods) = run([Ok("one"), Ok("two")]);
        assert_eq!((result, methods), (Ok("one"), vec![1]));
        let (result, methods) = run([Err(VP8_ENC_ERROR_OUT_OF_MEMORY), Ok("two")]);
        assert_eq!(
            (result, methods),
            (Err(VP8_ENC_ERROR_OUT_OF_MEMORY), vec![1])
        );
        let (result, methods) = run([
            Err(VP8_ENC_ERROR_PARTITION0_OVERFLOW),
            Err(VP8_ENC_ERROR_PARTITION0_OVERFLOW),
        ]);
        assert_eq!(
            (result, methods),
            (Err(VP8_ENC_ERROR_PARTITION0_OVERFLOW), vec![1, 2])
        );
    }

    #[test]
    fn a_transparent_lossy_webp_keeps_its_profile_and_alpha() {
        let dir = temp_dir("alpha-webp");
        let profile = fake_profile();
        let picture = image::RgbaImage::from_fn(40, 30, |x, y| {
            let Rgb([r, g, b]) = *noise(40, 30).get_pixel(x, y);
            Rgba([r, g, b, if x < 20 { 255 } else { (y * 8) as u8 }])
        });
        let (with, without) = (dir.join("with.webp"), dir.join("without.webp"));
        let write = |profile: Option<Vec<u8>>, output: &Path| {
            let image = DynamicImage::ImageRgba8(picture.clone());
            write_image(image, profile, ImageFormat::WebP, encoding(true), output).unwrap();
        };
        write(Some(profile.clone()), &with);
        write(None, &without);
        assert_eq!(profile_of(&with), Some(profile));
        assert_eq!(profile_of(&without), None);
        let alpha = |path: &Path| image::open(path).unwrap().to_rgba8();
        assert_eq!(alpha(&with), alpha(&without));
        assert!(alpha(&with).pixels().any(|pixel| pixel.0[3] < 255));
        let _ = fs::remove_dir_all(&dir);
    }
}
