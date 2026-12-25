//! Upscaling picture files: every format that can be converted, with its color
//! profile, transparency and 16 bits, and GIF animations.

use crate::convert::{
    Encoding, MAX_WEBP_SIDE, Source, create, extension_of, image_format, read_image, write_image,
};
use crate::gif::{HALF, Palette, Rgb, TRANSPARENT, changes, dither};
use crate::job::Job;
use crate::upscale::{Frame, Hooks, PAD, Rect, Sample, Scale, Upscaler, changed_rect, paste};
use anyhow::{Context, Result, anyhow, bail};
use image::codecs::gif::GifDecoder;
use image::{AnimationDecoder, DynamicImage, ImageBuffer, ImageDecoder, ImageReader, RgbaImage};
use rayon::prelude::*;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// The quality of JPEG and lossy WebP files that are made: high, because the
/// picture is big and the artifacts of the source are what the network sees.
const QUALITY: u8 = 92;
/// More pixels than this need gigabytes, and no program can open them.
const MAX_OUTPUT_PIXELS: u64 = 400_000_000;
/// Pixels of every GIF frame that the palette is chosen from.
const SAMPLES_PER_FRAME: usize = 4096;

/// Makes a picture file `scale` times larger.
pub fn upscale_picture(input: &Path, output: &Path, scale: Scale, job: &Job) -> Result<()> {
    // Everything that can be known without the network comes first, as loading
    // it takes a moment.
    let target = extension_of(output);
    let lossy_webp = prepare(input, &target, scale)?;
    // Reading a big picture takes as long as loading the network, so both go at
    // once. A GIF for a GIF is read by `upscale_gif`.
    let (up, read) = std::thread::scope(|scope| {
        let reader = scope.spawn(|| read_ahead(input, &target));
        let up = Upscaler::for_job(scale, job);
        let read = reader
            .join()
            .unwrap_or_else(|_| Some(Err(read_error(input))));
        (up, read)
    });
    // A card that fails is no end for the picture: the upscaler goes on the
    // processor by itself.
    let up = up?;
    upscale_with(&up, input, output, lossy_webp, read, job)?;
    up.finish();
    Ok(())
}

fn read_error(input: &Path) -> anyhow::Error {
    anyhow!("Could not read image {}", input.display())
}

fn read_picture(input: &Path) -> Result<Source> {
    read_image(input).with_context(|| read_error(input).to_string())
}

/// The picture, unless a GIF is made of a GIF.
fn read_ahead(input: &Path, target: &str) -> Option<Result<Source>> {
    let gif_for_gif = target == "gif" && is_gif(input).unwrap_or(false);
    (!gif_for_gif).then(|| read_picture(input))
}

/// Refuses what cannot be upscaled. True for a lossy WebP.
fn prepare(input: &Path, target: &str, scale: Scale) -> Result<bool> {
    check_size(input, target, scale)?;
    // Only a .gif keeps its frames; a second one is all that is looked for.
    if target != "gif" && is_gif(input)? && gif_frames(input)?.take(2).count() > 1 {
        bail!("This is an animated GIF: name it .gif to upscale it.");
    }
    inspect(input)
}

fn upscale_with(
    up: &Upscaler,
    input: &Path,
    output: &Path,
    lossy_webp: bool,
    read: Option<Result<Source>>,
    job: &Job,
) -> Result<()> {
    let target = extension_of(output);
    let format = image_format(&target)?;

    // Writing the file takes a moment too.
    let progress = |done: f32| job.report(done * 0.95);
    let cancelled = || job.is_cancelled();
    let hooks = Hooks {
        progress: &progress,
        cancelled: &cancelled,
    };

    let mut single = None;
    if target == "gif" && is_gif(input)? {
        match upscale_gif(up, input, output, hooks)? {
            Gif::Done => {
                job.report(1.0);
                return Ok(());
            }
            Gif::Still(frame) => single = Some(frame),
        }
    }
    let (image, profile) = match single {
        Some(frame) => (DynamicImage::ImageRgba8(frame), None),
        None => {
            let Source { image, profile, .. } = read.unwrap_or_else(|| read_picture(input))?;
            (image, profile)
        }
    };
    let image = enlarge_image(up, image, hooks)?;
    if job.is_cancelled() {
        bail!("Cancelled");
    }
    let encoding = Encoding {
        jpeg_quality: QUALITY,
        webp_quality: f32::from(QUALITY),
        lossy_webp,
    };
    write_image(image, profile, format, encoding, output)?;
    job.report(1.0);
    Ok(())
}

/// Refuses results that are too large, from the header of the picture alone.
fn check_size(input: &Path, target: &str, scale: Scale) -> Result<()> {
    let reader = ImageReader::open(input)
        .and_then(ImageReader::with_guessed_format)
        .with_context(|| format!("Could not read image {}", input.display()))?;
    let size = reader
        .into_dimensions()
        .with_context(|| format!("Could not read image {}", input.display()))?;
    check_dimensions(target, size, scale)
}

/// Refuses a result of this size in this format.
pub fn check_dimensions(target: &str, (width, height): (u32, u32), scale: Scale) -> Result<()> {
    let factor = scale.factor() as u64;
    let (width, height) = (u64::from(width) * factor, u64::from(height) * factor);
    if width * height > MAX_OUTPUT_PIXELS {
        bail!("The result would be too large.");
    }
    let limit = match target {
        "jpg" | "jpeg" => Some(("JPEG", 65535)),
        "webp" => Some(("WebP", u64::from(MAX_WEBP_SIDE))),
        "gif" => Some(("GIF", 65535)),
        _ => None,
    };
    if let Some((name, most)) = limit
        && width.max(height) > most
    {
        bail!("The result would be too large for a {name}.");
    }
    Ok(())
}

/// The size of a picture as it is shown, from its header: cameras store
/// pictures turned, and the size swaps with it.
pub fn picture_size(input: &Path) -> Option<(u32, u32)> {
    use image::metadata::Orientation;
    let mut decoder = ImageReader::open(input)
        .ok()?
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    let (width, height) = decoder.dimensions();
    let turned = matches!(
        decoder.orientation().unwrap_or(Orientation::NoTransforms),
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    );
    Some(if turned {
        (height, width)
    } else {
        (width, height)
    })
}

/// Looks into the file before the work starts: animated PNG and WebP files and
/// TIFF files with several pages are refused, as only the first frame or page
/// would be left. True for a picture that is lossy already, so that a WebP made
/// of it is lossy too.
fn inspect(input: &Path) -> Result<bool> {
    let mut file = BufReader::new(File::open(input)?);
    let mut head = [0; 12];
    if file.read_exact(&mut head).is_err() {
        // Not a picture; reading it will say so.
        return Ok(false);
    }
    file.rewind()?;
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        if png_is_animated(&mut file)? {
            bail!("Animated PNG files cannot be upscaled.");
        }
    } else if head.starts_with(b"RIFF") && &head[8..] == b"WEBP" {
        return webp_is_lossy(&mut file);
    } else if head.starts_with(b"\xff\xd8\xff") {
        return Ok(true);
    } else if (head.starts_with(b"II*\0") || head.starts_with(b"MM\0*"))
        && tiff_has_pages(&mut file, head[0] == b'M')
    {
        bail!("TIFF files with several pages cannot be upscaled.");
    }
    Ok(false)
}

/// The most directories of a TIFF that are looked at: a damaged file can point
/// back to itself.
const MAX_TIFF_DIRECTORIES: usize = 64;

/// Whether a TIFF has a second page. Thumbnails and masks do not count. What
/// cannot be read is left to the decoder.
fn tiff_has_pages(file: &mut (impl Read + Seek), big_endian: bool) -> bool {
    let number = |bytes: &[u8]| {
        let mut bytes = bytes.to_vec();
        if !big_endian {
            bytes.reverse();
        }
        bytes
            .iter()
            .fold(0_u64, |all, byte| all << 8 | u64::from(*byte))
    };
    let (mut next, mut seen, mut pages) = (4, Vec::new(), 0);
    for _ in 0..MAX_TIFF_DIRECTORIES {
        // The offset of the first directory, then the end of every directory.
        let Some(offset) = read_at(file, next, 4).map(|bytes| number(&bytes)) else {
            return false;
        };
        if offset == 0 || seen.contains(&offset) {
            return false;
        }
        seen.push(offset);
        let Some(count) = read_at(file, offset, 2).map(|bytes| number(&bytes)) else {
            return false;
        };
        let Some(entries) = read_at(file, offset + 2, count as usize * 12) else {
            return false;
        };
        let page = entries.as_chunks::<12>().0.iter().all(|entry| {
            let value = match number(&entry[2..4]) {
                3 => number(&entry[8..10]),
                _ => number(&entry[8..12]),
            };
            // Reduced resolution or mask, or the old tag for a thumbnail.
            !matches!((number(&entry[..2]), value), (254, value) if value & 5 != 0)
                && !matches!((number(&entry[..2]), value), (255, 2))
        });
        pages += u32::from(page);
        if pages == 2 {
            return true;
        }
        next = offset + 2 + count * 12;
    }
    false
}

fn read_at(file: &mut (impl Read + Seek), at: u64, length: usize) -> Option<Vec<u8>> {
    file.seek(SeekFrom::Start(at)).ok()?;
    let mut bytes = vec![0; length];
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

/// Whether there is an animation control chunk before the picture.
fn png_is_animated(file: &mut (impl Read + Seek)) -> Result<bool> {
    file.seek(SeekFrom::Start(8))?;
    let mut header = [0; 8];
    while file.read_exact(&mut header).is_ok() {
        let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        match &header[4..] {
            b"acTL" => return Ok(true),
            b"IDAT" | b"IEND" => break,
            // The data, and the checksum after it.
            _ => _ = file.seek_relative(i64::from(length) + 4),
        }
    }
    Ok(false)
}

/// Walks the chunks of a WebP up to its picture.
fn webp_is_lossy(file: &mut (impl Read + Seek)) -> Result<bool> {
    file.seek(SeekFrom::Start(12))?;
    let mut header = [0; 8];
    while file.read_exact(&mut header).is_ok() {
        let length = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        match &header[..4] {
            b"VP8 " => return Ok(true),
            b"VP8L" => return Ok(false),
            b"ANIM" | b"ANMF" => bail!("Animated WebP files cannot be upscaled."),
            b"VP8X" => {
                let mut flags = [0];
                file.read_exact(&mut flags)?;
                if flags[0] & 0x02 != 0 {
                    bail!("Animated WebP files cannot be upscaled.");
                }
                file.seek_relative(i64::from(length) - 1 + i64::from(length & 1))?;
            }
            // Chunks have an even length.
            _ => file.seek_relative(i64::from(length) + i64::from(length & 1))?,
        }
    }
    Ok(false)
}

fn is_gif(input: &Path) -> Result<bool> {
    let mut head = [0; 4];
    let mut file = File::open(input)?;
    Ok(file.read_exact(&mut head).is_ok() && &head == b"GIF8")
}

/// Makes the picture larger in the number format it has, color and alpha
/// separately.
fn enlarge_image(up: &Upscaler, image: DynamicImage, hooks: Hooks<'_>) -> Result<DynamicImage> {
    use DynamicImage::*;
    let factor = up.scale().factor() as u32;
    let (width, height) = (image.width(), image.height());
    let size = (width as usize, height as usize);
    let (new_width, new_height) = (width * factor, height * factor);
    // The enlarged samples are put back into a picture of the same kind.
    macro_rules! again {
        ($variant:ident, $buffer:expr, $colors:expr, $alpha:expr) => {{
            let samples = enlarge(up, $buffer.into_raw(), size, $colors, $alpha, hooks)?;
            let buffer = ImageBuffer::from_raw(new_width, new_height, samples);
            $variant(buffer.ok_or_else(|| anyhow!("The upscaled picture does not fit."))?)
        }};
    }
    Ok(match image {
        ImageLuma8(buffer) => again!(ImageLuma8, buffer, 1, false),
        ImageLumaA8(buffer) => again!(ImageLumaA8, buffer, 1, true),
        ImageRgb8(buffer) => again!(ImageRgb8, buffer, 3, false),
        ImageRgba8(buffer) => again!(ImageRgba8, buffer, 3, true),
        ImageLuma16(buffer) => again!(ImageLuma16, buffer, 1, false),
        ImageLumaA16(buffer) => again!(ImageLumaA16, buffer, 1, true),
        ImageRgb16(buffer) => again!(ImageRgb16, buffer, 3, false),
        ImageRgba16(buffer) => again!(ImageRgba16, buffer, 3, true),
        // Floating point pictures keep what 16 bits can.
        other if other.color().has_alpha() => {
            return enlarge_image(up, ImageRgba16(other.into_rgba16()), hooks);
        }
        other => return enlarge_image(up, ImageRgb16(other.into_rgb16()), hooks),
    })
}

/// Makes `pixels`, which have `colors` samples and maybe an alpha one, larger.
/// The alpha is made larger like a gray picture, which keeps cut-outs clean.
fn enlarge<T: Sample>(
    up: &Upscaler,
    mut pixels: Vec<T>,
    (width, height): (usize, usize),
    colors: usize,
    alpha: bool,
    hooks: Hooks<'_>,
) -> Result<Vec<T>> {
    let step = colors + usize::from(alpha);
    let opaque = !alpha
        || pixels
            .par_chunks_exact(step)
            .all(|pixel| pixel[colors] == T::MAX);
    if !opaque {
        bleed(&mut pixels, (width, height), step, colors);
    }
    let rect = Rect::whole(width, height);
    // The alpha takes as long as the color.
    let (colors_end, alpha_end) = if opaque { (1.0, 1.0) } else { (0.5, 1.0) };
    let color = hooks.within(0.0, colors_end, |hooks| {
        let frame = Frame {
            samples: &pixels,
            width,
            height,
            step,
            channels: colors,
        };
        up.upscale_rect(&frame, rect, hooks)
    })?;
    if !alpha {
        return Ok(color);
    }
    let alpha = if opaque {
        None
    } else {
        hooks.within(colors_end, alpha_end, |hooks| {
            let frame = Frame {
                samples: &pixels[colors..],
                width,
                height,
                step,
                channels: 1,
            };
            up.upscale_rect(&frame, rect, hooks).map(Some)
        })?
    };
    Ok(merge(&color, alpha.as_deref(), colors))
}

/// Puts the alpha, or full opacity, after the colors of every pixel.
fn merge<T: Sample>(color: &[T], alpha: Option<&[T]>, colors: usize) -> Vec<T> {
    let mut pixels = vec![T::default(); color.len() / colors * (colors + 1)];
    pixels
        .par_chunks_exact_mut(colors + 1)
        .zip(color.par_chunks_exact(colors))
        .enumerate()
        .with_min_len(1 << 14)
        .for_each(|(index, (pixel, color))| {
            pixel[..colors].copy_from_slice(color);
            pixel[colors] = alpha.map_or(T::MAX, |alpha| alpha[index]);
        });
    pixels
}

/// Gives the pixels that are fully transparent the color of the visible ones
/// next to them, a ring after the other. Their own color is hidden, often black,
/// and would be mixed into the edges of the shape.
fn bleed<T: Sample>(pixels: &mut [T], (width, height): (usize, usize), step: usize, colors: usize) {
    // 0 is hidden, 1 is known, 2 is hidden and already in the next ring.
    let mut known: Vec<u8> = pixels
        .par_chunks_exact(step)
        .map(|pixel| u8::from(pixel[colors] != T::default()))
        .collect();
    if known.iter().all(|known| *known == 1) || !known.contains(&1) {
        return;
    }
    // Only the pixels at the edge of the known ones are looked at, not all.
    let mut front: Vec<usize> = (0..height)
        .into_par_iter()
        .flat_map_iter(|y| {
            let known = &known;
            (0..width).filter_map(move |x| {
                let touches = || neighbours(x, y, width, height).any(|next| known[next] == 1);
                (known[y * width + x] == 0 && touches()).then_some(y * width + x)
            })
        })
        .collect();
    for _ in 0..PAD {
        if front.is_empty() {
            break;
        }
        // Every color comes from the rings before, so the order does not matter.
        let fills: Vec<[f32; 3]> = front
            .par_iter()
            .with_min_len(1024)
            .map(|&index| {
                let mut sum = [0.0; 3];
                let mut count = 0.0;
                for neighbour in neighbours(index % width, index / width, width, height) {
                    if known[neighbour] == 1 {
                        count += 1.0;
                        for (sum, value) in sum.iter_mut().zip(&pixels[neighbour * step..]) {
                            *sum += value.to_unit();
                        }
                    }
                }
                sum.map(|sum| sum / count)
            })
            .collect();
        for (&index, color) in front.iter().zip(fills) {
            for (value, color) in pixels[index * step..][..colors].iter_mut().zip(color) {
                *value = T::from_unit(color);
            }
            known[index] = 1;
        }
        let mut next = Vec::new();
        for &index in &front {
            for neighbour in neighbours(index % width, index / width, width, height) {
                if known[neighbour] == 0 {
                    known[neighbour] = 2;
                    next.push(neighbour);
                }
            }
        }
        for &index in &next {
            known[index] = 0;
        }
        front = next;
    }
}

/// The indices of the up to eight pixels around one.
fn neighbours(x: usize, y: usize, width: usize, height: usize) -> impl Iterator<Item = usize> {
    (y.saturating_sub(1)..=(y + 1).min(height - 1)).flat_map(move |row| {
        (x.saturating_sub(1)..=(x + 1).min(width - 1))
            .filter(move |column| (*column, row) != (x, y))
            .map(move |column| row * width + column)
    })
}

/// What became of a GIF.
enum Gif {
    Done,
    /// It has a single frame, which is a still picture.
    Still(RgbaImage),
}

/// What the first pass over the frames of a GIF finds.
struct Survey {
    frames: usize,
    transparent: bool,
    /// A few colors of every frame.
    samples: Vec<Rgb>,
    first: Option<RgbaImage>,
}

fn gif_frames(input: &Path) -> Result<image::Frames<'static>> {
    let file = BufReader::new(File::open(input)?);
    Ok(GifDecoder::new(file)
        .with_context(|| format!("Could not read image {}", input.display()))?
        .into_frames())
}

/// Reads the frames once without keeping them, to choose the colors from the
/// originals, which are far fewer pixels than the result.
fn survey_gif(input: &Path, hooks: Hooks<'_>) -> Result<Survey> {
    let mut survey = Survey {
        frames: 0,
        transparent: false,
        samples: Vec::new(),
        first: None,
    };
    for frame in gif_frames(input)? {
        if (hooks.cancelled)() {
            bail!("Cancelled");
        }
        let buffer = frame
            .with_context(|| format!("Could not read image {}", input.display()))?
            .into_buffer();
        let pixels = buffer.as_raw().as_chunks::<4>().0;
        survey.transparent |= pixels.iter().any(|pixel| pixel[3] < HALF);
        let stride = (pixels.len() / SAMPLES_PER_FRAME).max(1);
        survey.samples.extend(
            pixels
                .iter()
                .step_by(stride)
                .filter(|pixel| pixel[3] >= HALF)
                .map(|&[r, g, b, _]| [r, g, b]),
        );
        survey.frames += 1;
        survey.first = (survey.frames == 1).then_some(buffer);
    }
    if survey.frames == 0 {
        bail!("The picture is empty.");
    }
    Ok(survey)
}

/// Upscales every frame with its delay and the loop count. Only one byte per
/// pixel is kept of a frame once it is made, as the palette was chosen before.
fn upscale_gif(up: &Upscaler, input: &Path, output: &Path, hooks: Hooks<'_>) -> Result<Gif> {
    let survey = hooks.within(0.0, 0.02, |hooks| survey_gif(input, hooks))?;
    if survey.frames == 1
        && let Some(first) = survey.first
    {
        return Ok(Gif::Still(first));
    }
    let mut samples = survey.samples;
    if samples.is_empty() {
        samples.push([0, 0, 0]);
    }
    let palette = Palette::choose(samples.len(), |index| Some(samples[index]));
    drop(samples);

    let factor = up.scale().factor();
    let mut frames = gif_frames(input)?.peekable();
    let (width, height) = frames
        .peek()
        .and_then(|frame| frame.as_ref().ok())
        .map(|frame| frame.buffer().dimensions())
        .ok_or_else(|| anyhow!("The picture is empty."))?;
    let size = (width as usize, height as usize);
    let side = |value: u32| {
        u16::try_from(value as usize * factor).context("The result would be too large for a GIF.")
    };
    let (new_width, new_height) = (side(width)?, side(height)?);

    let mut encoder =
        ::gif::Encoder::new(create(output)?, new_width, new_height, &palette.bytes())?;
    let repeat = ::gif::DecodeOptions::new()
        .read_info(File::open(input)?)
        .map_or_else(|_| ::gif::Repeat::Infinite, |decoder| decoder.repeat());
    encoder.set_repeat(repeat)?;

    // The source of the previous frame, and what was made of it.
    let mut previous: Option<(Vec<u8>, Vec<u8>)> = None;
    for (index, frame) in frames.enumerate() {
        if (hooks.cancelled)() {
            bail!("Cancelled");
        }
        let frame = frame?;
        let (milliseconds, per) = frame.delay().numer_denom_ms();
        let delay = u16::try_from((milliseconds / per.max(1) + 5) / 10).unwrap_or(u16::MAX);
        let pixels = frame.into_buffer().into_raw();

        let from = 0.02 + 0.98 * index as f32 / survey.frames as f32;
        let to = 0.02 + 0.98 * (index + 1) as f32 / survey.frames as f32;
        // Frames usually change only a part, and only that is made again. With
        // holes every frame is whole, so it is all or nothing.
        let whole = Rect::whole(size.0, size.1);
        let area = match &previous {
            Some((source, _)) if survey.transparent => (*source != pixels).then_some(whole),
            Some((source, _)) => changed_rect(source, &pixels, size, 4),
            None => Some(whole),
        };
        let compute = |area: Rect, last: Option<&[u8]>| -> Result<Vec<u8>> {
            let part = hooks.within(from, to, |hooks| {
                gif_indices(up, &pixels, size, area, &palette, hooks)
            })?;
            let Some(last) = last.filter(|_| area != whole) else {
                return Ok(part);
            };
            let mut canvas = last.to_vec();
            let scaled = Rect {
                x: area.x * factor,
                y: area.y * factor,
                width: area.width * factor,
                height: area.height * factor,
            };
            paste(&mut canvas, usize::from(new_width), 1, scaled, &part);
            Ok(canvas)
        };
        // A frame that repeats the one before costs nothing.
        let (last, fresh) = match (previous.take(), area) {
            (Some((_, last)), None) => (Some(last), None),
            (Some((_, last)), Some(area)) => {
                let fresh = compute(area, Some(&last))?;
                (Some(last), Some(fresh))
            }
            (None, _) => (None, Some(compute(whole, None)?)),
        };
        let indices = fresh.as_deref().or(last.as_deref()).unwrap_or_default();

        let mut frame = if survey.transparent {
            // Every frame is drawn whole on a cleared background, so nothing
            // shines through the holes of a later one.
            ::gif::Frame {
                width: new_width,
                height: new_height,
                buffer: std::borrow::Cow::Borrowed(indices),
                transparent: Some(TRANSPARENT),
                dispose: ::gif::DisposalMethod::Background,
                ..Default::default()
            }
        } else {
            changes(last.as_deref(), indices, usize::from(new_width))
        };
        frame.delay = delay;
        encoder.write_frame(&frame)?;
        drop(frame);
        previous = Some((pixels, fresh.or(last).unwrap_or_default()));
    }
    encoder.into_inner()?.flush()?;
    Ok(Gif::Done)
}

/// The palette index of every pixel of an enlarged `area` of a frame.
fn gif_indices(
    up: &Upscaler,
    pixels: &[u8],
    (width, height): (usize, usize),
    area: Rect,
    palette: &Palette,
    hooks: Hooks<'_>,
) -> Result<Vec<u8>> {
    let clear = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .any(|pixel| pixel[3] < HALF);
    // The frame itself stays as it is, to tell whether the next one repeats it.
    let bled;
    let pixels = if clear {
        let mut copy = pixels.to_vec();
        bleed(&mut copy, (width, height), 4, 3);
        bled = copy;
        &bled[..]
    } else {
        pixels
    };
    let rect = area;
    let (colors_end, alpha_end) = if clear { (0.5, 1.0) } else { (1.0, 1.0) };
    let colors = hooks.within(0.0, colors_end, |hooks| {
        let frame = Frame {
            samples: pixels,
            width,
            height,
            step: 4,
            channels: 3,
        };
        up.upscale_rect(&frame, rect, hooks)
    })?;
    let mut indices = dither(&colors, area.width * up.scale().factor(), palette);
    if clear {
        let alpha = hooks.within(colors_end, alpha_end, |hooks| {
            let frame = Frame {
                samples: &pixels[3..],
                width,
                height,
                step: 4,
                channels: 1,
            };
            up.upscale_rect(&frame, rect, hooks)
        })?;
        for (index, alpha) in indices.iter_mut().zip(alpha) {
            if alpha < HALF {
                *index = TRANSPARENT;
            }
        }
    }
    Ok(indices)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::upscale_file;
    use crate::upscale::testing::{engine, engine_on, take_turn};
    use image::codecs::png::PngEncoder;
    use image::{GenericImageView, ImageDecoder, ImageEncoder, Rgb, Rgba};
    use std::io::Cursor;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("upscale-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Like `upscale_picture`, with an upscaler that several pictures share.
    fn upscale(up: &Upscaler, input: &Path, output: &Path) -> Result<()> {
        let target = extension_of(output);
        let lossy = prepare(input, &target, up.scale())?;
        let read = read_ahead(input, &target);
        upscale_with(up, input, output, lossy, read, &Job::default())
    }

    /// A smooth picture with some noise, which leaves the network something to do.
    /// `grain` is how many levels the noise has.
    fn noisy(width: u32, height: u32, grain: u32) -> image::RgbImage {
        let mut state = 7_u32;
        let mut noise = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) % grain
        };
        let base = smooth(width, height);
        image::RgbImage::from_fn(width, height, |x, y| {
            let Rgb(color) = *base.get_pixel(x, y);
            Rgb(color.map(|channel| (u32::from(channel) + noise()).min(255) as u8))
        })
    }

    /// A gradient with a disc: what photos are like, but without noise that the
    /// network would take for something to remove.
    fn smooth(width: u32, height: u32) -> image::RgbImage {
        image::RgbImage::from_fn(width, height, |x, y| {
            let inside = (x as f32 - width as f32 / 2.0).hypot(y as f32 - height as f32 / 2.0)
                < height as f32 / 3.0;
            Rgb([
                (x * 200 / width.max(1)) as u8 + 20,
                (y * 200 / height.max(1)) as u8 + 20,
                if inside { 230 } else { 60 },
            ])
        })
    }

    fn mean_color(image: &DynamicImage) -> [f64; 3] {
        let image = image.to_rgb8();
        let mut sums = [0.0; 3];
        for pixel in image.pixels() {
            for (sum, value) in sums.iter_mut().zip(pixel.0) {
                *sum += f64::from(value);
            }
        }
        sums.map(|sum| sum / f64::from(image.width() * image.height()))
    }

    fn max_difference(one: &DynamicImage, other: &DynamicImage) -> u8 {
        assert_eq!(one.dimensions(), other.dimensions());
        let (one, other) = (one.to_rgba8(), other.to_rgba8());
        one.as_raw()
            .iter()
            .zip(other.as_raw())
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0)
    }

    /// A stand-in for a real profile: only the size and the color space count.
    fn fake_profile() -> Vec<u8> {
        let mut profile: Vec<u8> = (0..200).map(|n| n as u8).collect();
        profile[16..20].copy_from_slice(b"RGB ");
        profile
    }

    #[test]
    fn keeps_formats_sizes_and_the_mean_color() {
        let Some((_turn, up)) = engine(Scale::Two) else {
            return;
        };
        let dir = temp_dir("formats");
        let source = smooth(60, 40);
        let mean = mean_color(&DynamicImage::ImageRgb8(source.clone()));
        let mut input_path = dir.join("in.png");
        source.save(&input_path).unwrap();
        for target in ["png", "bmp", "tiff", "tif", "jpg", "jpeg", "webp", "gif"] {
            input_path = dir.join(format!("in.{target}"));
            source.save(&input_path).unwrap();
            let output = dir.join(format!("out.{target}"));
            upscale(&up, &input_path, &output).unwrap();
            let result = image::open(&output).unwrap();
            assert_eq!(result.dimensions(), (120, 80), "{target}");
            let found = mean_color(&result);
            // A GIF has 255 colors, and the JPEGs are lossy.
            let allowed = 1.0;
            for (found, wanted) in found.iter().zip(mean) {
                assert!(
                    (found - wanted).abs() <= allowed,
                    "{target}: {found} {wanted}"
                );
            }
        }
        // The mean of the plain resizing agrees as well.
        let plain =
            image::imageops::resize(&source, 120, 80, image::imageops::FilterType::Lanczos3);
        let plain = mean_color(&DynamicImage::ImageRgb8(plain));
        let result = mean_color(&image::open(dir.join("out.png")).unwrap());
        for (found, plain) in result.iter().zip(plain) {
            assert!((found - plain).abs() <= 1.0, "{found} {plain}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keeps_gray_alpha_16_bits_and_the_profile() {
        let Some((_turn, up)) = engine(Scale::Two) else {
            return;
        };
        let dir = temp_dir("kinds");
        let rgb = smooth(24, 16);
        let pictures = [
            DynamicImage::ImageRgb8(rgb.clone()).grayscale(),
            DynamicImage::ImageLumaA8(
                DynamicImage::ImageRgb8(rgb.clone())
                    .grayscale()
                    .into_luma_alpha8(),
            ),
            DynamicImage::ImageRgba8(DynamicImage::ImageRgb8(rgb.clone()).into_rgba8()),
            DynamicImage::ImageRgb16(DynamicImage::ImageRgb8(rgb.clone()).into_rgb16()),
            DynamicImage::ImageRgba16(DynamicImage::ImageRgb8(rgb.clone()).into_rgba16()),
            DynamicImage::ImageLuma16(DynamicImage::ImageRgb8(rgb).into_luma16()),
        ];
        for (index, picture) in pictures.iter().enumerate() {
            let (input, output) = (
                dir.join(format!("{index}.png")),
                dir.join(format!("{index}-up.png")),
            );
            picture.save(&input).unwrap();
            upscale(&up, &input, &output).unwrap();
            let result = image::open(&output).unwrap();
            assert_eq!(result.color(), picture.color(), "{index}");
            assert_eq!(result.dimensions(), (48, 32), "{index}");
            // Compare in 16 bits: the mean stays about where it was.
            let (before, after) = (picture.to_rgb16(), result.to_rgb16());
            let mean = |image: &image::ImageBuffer<Rgb<u16>, Vec<u16>>| {
                image.as_raw().iter().map(|v| f64::from(*v)).sum::<f64>()
                    / image.as_raw().len() as f64
            };
            assert!((mean(&before) - mean(&after)).abs() < 257.0, "{index}");
        }
        // An opaque picture stays opaque, and 16 bits use more than 256 values.
        let sixteen = image::open(dir.join("3-up.png")).unwrap().to_rgb16();
        let distinct: std::collections::HashSet<u16> = sixteen.as_raw().iter().copied().collect();
        assert!(distinct.len() > 256, "{} values", distinct.len());
        let alpha = image::open(dir.join("2-up.png")).unwrap().to_rgba8();
        assert!(alpha.pixels().all(|pixel| pixel[3] == 255));

        // The profile goes along.
        let profile = fake_profile();
        let input = dir.join("profile.png");
        let mut bytes = Cursor::new(Vec::new());
        let mut encoder = PngEncoder::new(&mut bytes);
        encoder.set_icc_profile(profile.clone()).unwrap();
        DynamicImage::ImageRgb8(noisy(20, 20, 8))
            .write_with_encoder(encoder)
            .unwrap();
        std::fs::write(&input, bytes.into_inner()).unwrap();
        let output = dir.join("profile-up.png");
        upscale(&up, &input, &output).unwrap();
        let mut decoder = ImageReader::open(&output).unwrap().into_decoder().unwrap();
        assert_eq!(decoder.icc_profile().unwrap(), Some(profile));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tiny_pictures_work() {
        let Some((_turn, up)) = engine(Scale::Two) else {
            return;
        };
        let dir = temp_dir("tiny");
        for (width, height) in [(1, 1), (1, 500), (3, 3)] {
            let (input, output) = (dir.join("in.png"), dir.join("out.png"));
            noisy(width, height, 8).save(&input).unwrap();
            upscale(&up, &input, &output).unwrap();
            let result = image::open(&output).unwrap();
            assert_eq!(result.dimensions(), (width * 2, height * 2));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tiles_leave_no_seams() {
        // The processor calculates the same numbers whatever the shape of the
        // tile, so the graphics card's rounding cannot hide a seam.
        let Some((_turn, mut up)) = engine_on(Scale::Two, false) else {
            return;
        };
        let dir = temp_dir("seams");
        // The same picture in one piece and in many.
        let (input, whole, tiled) = (
            dir.join("n.png"),
            dir.join("whole.png"),
            dir.join("tiled.png"),
        );
        noisy(97, 71, 32).save(&input).unwrap();
        upscale(&up, &input, &whole).unwrap();
        up.limit_tile(31, 23);
        upscale(&up, &input, &tiled).unwrap();
        let difference =
            max_difference(&image::open(&whole).unwrap(), &image::open(&tiled).unwrap());
        assert!(difference <= 2, "{difference}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transparent_edges_have_no_dark_halo() {
        let Some((_turn, up)) = engine(Scale::Two) else {
            return;
        };
        let dir = temp_dir("halo");
        // A white disc whose hidden surroundings are black.
        let disc = image::RgbaImage::from_fn(48, 48, |x, y| {
            let distance = ((x as f32 - 23.5).powi(2) + (y as f32 - 23.5).powi(2)).sqrt();
            if distance < 14.0 {
                Rgba([250, 250, 250, 255])
            } else {
                Rgba([0, 0, 0, 0])
            }
        });
        let (input, output) = (dir.join("disc.png"), dir.join("disc-up.png"));
        disc.save(&input).unwrap();
        upscale(&up, &input, &output).unwrap();
        let result = image::open(&output).unwrap().to_rgba8();
        assert_eq!(result.dimensions(), (96, 96));
        let mut visible = 0;
        for pixel in result.pixels().filter(|pixel| pixel[3] >= 32) {
            visible += 1;
            assert!(
                pixel.0[..3].iter().all(|channel| *channel >= 230),
                "{pixel:?}"
            );
        }
        assert!(visible > 1000);
        // The corners stay clear.
        assert_eq!(result.get_pixel(0, 0)[3], 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A GIF made with the `gif` crate: `frames` are (color, delay in 1/100 s),
    /// and every second pixel is clear where `hole` is set.
    fn write_gif(path: &Path, frames: &[([u8; 3], u16)], hole: bool, repeat: ::gif::Repeat) {
        let mut encoder = ::gif::Encoder::new(File::create(path).unwrap(), 16, 12, &[]).unwrap();
        encoder.set_repeat(repeat).unwrap();
        for (color, delay) in frames {
            let pixels: Vec<u8> = (0..16 * 12)
                .flat_map(|index| match (hole, index % 16 < 4) {
                    (true, true) => [0, 0, 0, 0],
                    _ => [
                        color[0],
                        color[1].wrapping_add((index % 7) as u8 * 3),
                        color[2],
                        255,
                    ],
                })
                .collect();
            let mut frame = ::gif::Frame::from_rgba(16, 12, &mut pixels.clone());
            frame.delay = *delay;
            encoder.write_frame(&frame).unwrap();
        }
    }

    #[test]
    fn gifs_keep_frames_delays_and_loops() {
        let Some((_turn, up)) = engine(Scale::Two) else {
            return;
        };
        let dir = temp_dir("gif");
        let frames = [([200, 20, 30], 7), ([20, 200, 30], 3), ([20, 30, 200], 12)];
        for (name, hole, repeat) in [
            ("plain", false, ::gif::Repeat::Infinite),
            ("holes", true, ::gif::Repeat::Finite(3)),
            ("once", false, ::gif::Repeat::Finite(0)),
        ] {
            let (input, output) = (
                dir.join(format!("{name}.gif")),
                dir.join(format!("{name}-up.gif")),
            );
            write_gif(&input, &frames, hole, repeat);
            upscale(&up, &input, &output).unwrap();

            let decoder = ::gif::DecodeOptions::new()
                .read_info(File::open(&output).unwrap())
                .unwrap();
            assert!(decoder.repeat() == repeat, "{name}");
            let shown = GifDecoder::new(BufReader::new(File::open(&output).unwrap()))
                .unwrap()
                .into_frames()
                .collect_frames()
                .unwrap();
            assert_eq!(shown.len(), 3, "{name}");
            let delays: Vec<u32> = shown
                .iter()
                .map(|frame| frame.delay().numer_denom_ms().0)
                .collect();
            assert_eq!(delays, [70, 30, 120], "{name}");
            for (frame, (color, _)) in shown.iter().zip(&frames) {
                assert_eq!(frame.buffer().dimensions(), (32, 24));
                let middle = frame.buffer().get_pixel(20, 12);
                assert_eq!(middle[3], 255);
                assert!(
                    middle.0[..3]
                        .iter()
                        .zip(color)
                        .all(|(a, b)| a.abs_diff(*b) < 40),
                    "{name} {middle:?}"
                );
                assert_eq!(
                    frame.buffer().get_pixel(0, 0)[3],
                    if hole { 0 } else { 255 }
                );
            }
        }

        // A GIF with one frame is a picture.
        let (input, output) = (dir.join("one.gif"), dir.join("one-up.gif"));
        write_gif(&input, &frames[..1], false, ::gif::Repeat::Infinite);
        upscale(&up, &input, &output).unwrap();
        assert_eq!(image::open(&output).unwrap().dimensions(), (32, 24));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelling_removes_the_file() {
        let Some(_turn) = take_turn() else { return };
        let dir = temp_dir("cancel");
        let (input, output) = (dir.join("in.png"), dir.join("out.png"));
        noisy(40, 40, 8).save(&input).unwrap();
        std::fs::write(&output, b"").unwrap();
        let job = Job::default();
        job.cancel();
        let err = upscale_file(&input, &output, Scale::Two, &job).unwrap_err();
        assert_eq!(err.to_string(), "Cancelled");
        assert!(!output.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A BMP that is only a header, which is all that the size check reads.
    fn bmp_header(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"BM".to_vec();
        bytes.extend_from_slice(&[0; 8]);
        bytes.extend_from_slice(&54_u32.to_le_bytes());
        bytes.extend_from_slice(&40_u32.to_le_bytes());
        bytes.extend_from_slice(&width.to_le_bytes());
        bytes.extend_from_slice(&height.to_le_bytes());
        bytes.extend_from_slice(&[1, 0, 24, 0]);
        bytes.resize(54, 0);
        bytes
    }

    #[test]
    fn results_that_are_too_large_are_refused_at_once() {
        let dir = temp_dir("large");
        let input = dir.join("big.bmp");
        std::fs::write(&input, bmp_header(10_001, 10_001)).unwrap();
        let message = |target: &str, scale| prepare(&input, target, scale).unwrap_err().to_string();
        assert_eq!(message("png", Scale::Two), "The result would be too large.");
        std::fs::write(&input, bmp_header(40_000, 1)).unwrap();
        assert_eq!(
            message("jpg", Scale::Two),
            "The result would be too large for a JPEG."
        );
        assert_eq!(
            message("webp", Scale::Two),
            "The result would be too large for a WebP."
        );
        assert_eq!(
            message("gif", Scale::Two),
            "The result would be too large for a GIF."
        );
        assert!(prepare(&input, "png", Scale::Two).is_ok());
        assert!(
            prepare(&input, "jpg", Scale::Two).is_err()
                && prepare(&input, "bmp", Scale::Four).is_ok()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn animations_are_refused_and_lossy_webps_found() {
        let chunk = |kind: &[u8], length: u32| {
            let mut bytes = length.to_be_bytes().to_vec();
            bytes.extend_from_slice(kind);
            bytes.resize(bytes.len() + length as usize + 4, 0);
            bytes
        };
        let signature = b"\x89PNG\r\n\x1a\n";
        let animated = [
            &signature[..],
            &chunk(b"IHDR", 13),
            &chunk(b"acTL", 8),
            &chunk(b"IDAT", 3),
        ]
        .concat();
        let still = [
            &signature[..],
            &chunk(b"IHDR", 13),
            &chunk(b"IDAT", 3),
            &chunk(b"acTL", 8),
        ]
        .concat();
        assert!(png_is_animated(&mut Cursor::new(animated)).unwrap());
        assert!(!png_is_animated(&mut Cursor::new(still)).unwrap());

        let webp = |chunks: &[(&[u8; 4], Vec<u8>)]| {
            let mut bytes = b"RIFF\0\0\0\0WEBP".to_vec();
            for (kind, data) in chunks {
                bytes.extend_from_slice(*kind);
                bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
                bytes.extend_from_slice(data);
                bytes.resize(bytes.len() + data.len() % 2, 0);
            }
            Cursor::new(bytes)
        };
        let flags = |flag: u8| {
            let mut data = vec![0; 10];
            data[0] = flag;
            data
        };
        assert!(webp_is_lossy(&mut webp(&[(b"VP8 ", vec![0; 5])])).unwrap());
        assert!(!webp_is_lossy(&mut webp(&[(b"VP8L", vec![0; 5])])).unwrap());
        assert!(
            webp_is_lossy(&mut webp(&[
                (b"VP8X", flags(0x20)),
                (b"ICCP", vec![1; 3]),
                (b"VP8 ", vec![0; 4])
            ]))
            .unwrap()
        );
        let animation = webp_is_lossy(&mut webp(&[(b"VP8X", flags(0x02)), (b"ANIM", vec![0; 6])]));
        assert_eq!(
            animation.unwrap_err().to_string(),
            "Animated WebP files cannot be upscaled."
        );
        let dir = temp_dir("animated");
        let disguised = dir.join("gif.png");
        let frames = [([200, 20, 30], 7), ([20, 200, 30], 3)];
        write_gif(&disguised, &frames, false, ::gif::Repeat::Infinite);
        assert!(prepare(&disguised, "png", Scale::Two).is_err());
        write_gif(&disguised, &frames[..1], false, ::gif::Repeat::Infinite);
        assert!(prepare(&disguised, "png", Scale::Two).is_ok());
        let path = dir.join("a.png");
        std::fs::write(&path, [&signature[..], &chunk(b"acTL", 8)].concat()).unwrap();
        assert_eq!(
            inspect(&path).unwrap_err().to_string(),
            "Animated PNG files cannot be upscaled."
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transparent_pixels_take_the_color_of_their_neighbours() {
        // 5 × 1: one red pixel in the middle, black and clear around it.
        let mut pixels: Vec<u8> = [
            [0, 0, 0, 0],
            [0, 0, 0, 0],
            [200, 0, 0, 255],
            [0, 0, 0, 0],
            [0, 0, 0, 0],
        ]
        .concat();
        bleed(&mut pixels, (5, 1), 4, 3);
        let reds: Vec<u8> = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| pixel[0])
            .collect();
        assert_eq!(reds, [200; 5]);
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .map(|pixel| pixel[3])
                .eq([0, 0, 255, 0, 0])
        );

        let merged = merge(&[1_u8, 2, 3, 4, 5, 6], Some(&[9, 8]), 3);
        assert_eq!(merged, [1, 2, 3, 9, 4, 5, 6, 8]);
        assert_eq!(merge(&[7_u16, 8], None, 1), [7, u16::MAX, 8, u16::MAX]);
    }

    #[test]
    fn a_card_that_is_lost_comes_back_and_one_that_stays_lost_makes_the_processor_do_it() {
        let Some(_turn) = crate::upscale::testing::take_turn() else {
            return;
        };
        let note = Job::default();
        let mut up = Upscaler::for_job(Scale::Two, &note).unwrap();
        if !up.on_gpu() {
            return;
        }
        up.no_pauses();
        let dir = temp_dir("lost");
        let (input, output) = (dir.join("in.png"), dir.join("out.png"));
        noisy(40, 30, 8).save(&input).unwrap();
        let steady = dir.join("steady.png");
        upscale_with(&up, &input, &steady, false, None, &Job::default()).unwrap();

        // Lost once: the network is loaded again and the picture is the same.
        up.broken.store(1, std::sync::atomic::Ordering::SeqCst);
        upscale_with(&up, &input, &output, false, None, &Job::default()).unwrap();
        assert_eq!(up.reloads(), 1);
        assert!(up.on_gpu());
        let (steady, found) = (image::open(&steady).unwrap(), image::open(&output).unwrap());
        assert_eq!(max_difference(&steady, &found), 0);

        // Lost for good: three new tries, and then the processor, in place.
        up.broken.store(2, std::sync::atomic::Ordering::SeqCst);
        let job = Job::default();
        let start = std::time::Instant::now();
        upscale_with(&up, &input, &output, false, None, &job).unwrap();
        assert!(start.elapsed().as_secs() < 20);
        assert_eq!(image::open(&output).unwrap().dimensions(), (80, 60));
        assert!(!up.on_gpu());
        assert_eq!(
            note.noted().as_deref(),
            Some("This will be slow: using the processor\nThe graphics card failed")
        );
        // A cancelled job is not tried again.
        let job = Job::default();
        job.cancel();
        let err = upscale_with(&up, &input, &output, false, None, &job).unwrap_err();
        assert_eq!(err.to_string(), "Cancelled");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_size_is_that_of_the_picture_as_it_is_shown() {
        let dir = temp_dir("shown");
        let plain = dir.join("plain.jpg");
        noisy(30, 20, 8).save(&plain).unwrap();
        assert_eq!(picture_size(&plain), Some((30, 20)));
        // The same file with the orientation of a camera held upright.
        let mut bytes = std::fs::read(&plain).unwrap();
        let tiff: Vec<u8> = [
            b"II*\0".as_slice(),
            &8_u32.to_le_bytes(),
            &1_u16.to_le_bytes(),
            // Tag 0x0112, short, one value, which is 6.
            &[0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0],
            &0_u32.to_le_bytes(),
        ]
        .concat();
        let mut segment = b"\xff\xe1".to_vec();
        segment.extend_from_slice(&((2 + 6 + tiff.len()) as u16).to_be_bytes());
        segment.extend_from_slice(b"Exif\0\0");
        segment.extend_from_slice(&tiff);
        bytes.splice(2..2, segment);
        let turned = dir.join("turned.jpg");
        std::fs::write(&turned, bytes).unwrap();
        assert_eq!(picture_size(&turned), Some((20, 30)));
        assert_eq!(picture_size(&dir.join("missing.jpg")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The first version of `bleed`: every ring looks at every pixel.
    fn bleed_by_looking_at_all<T: Sample>(
        pixels: &mut [T],
        (width, height): (usize, usize),
        step: usize,
        colors: usize,
    ) {
        let mut known: Vec<bool> = pixels
            .chunks_exact(step)
            .map(|pixel| pixel[colors] != T::default())
            .collect();
        if known.iter().all(|known| *known) || !known.iter().any(|known| *known) {
            return;
        }
        for _ in 0..PAD {
            let mut fills = Vec::new();
            for y in 0..height {
                for x in 0..width {
                    if known[y * width + x] {
                        continue;
                    }
                    let mut sum = [0.0; 3];
                    let mut count = 0.0;
                    for neighbour in neighbours(x, y, width, height) {
                        if known[neighbour] {
                            count += 1.0;
                            for (sum, value) in sum.iter_mut().zip(&pixels[neighbour * step..]) {
                                *sum += value.to_unit();
                            }
                        }
                    }
                    if count > 0.0 {
                        fills.push((y * width + x, sum.map(|sum| sum / count)));
                    }
                }
            }
            if fills.is_empty() {
                break;
            }
            for (index, color) in fills {
                for (value, color) in pixels[index * step..][..colors].iter_mut().zip(color) {
                    *value = T::from_unit(color);
                }
                known[index] = true;
            }
        }
    }

    #[test]
    fn bleeding_from_the_edge_gives_the_same_pixels_as_looking_at_everything() {
        let mut state = 99_u32;
        let mut random = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state >> 8
        };
        // How many pixels in a thousand are visible.
        for (width, height, visible) in [
            (1, 1, 1000),
            (1, 1, 0),
            (1, 40, 30),
            (1, 40, 0),
            (37, 23, 20),
            (37, 23, 2),
            (37, 23, 500),
            (37, 23, 1000),
            (37, 23, 0),
        ] {
            for (step, colors) in [(4, 3), (2, 1)] {
                let mut pixels: Vec<u16> = (0..width * height * step)
                    .map(|index| {
                        let value = random() as u16;
                        if index % step == colors && random() % 1000 >= visible {
                            0
                        } else if index % step == colors {
                            value | 1
                        } else {
                            value
                        }
                    })
                    .collect();
                let mut small: Vec<u8> = pixels.iter().map(|value| (*value >> 8) as u8).collect();
                for index in (colors..small.len()).step_by(step) {
                    small[index] = u8::from(pixels[index] != 0);
                }
                let size = (width, height);
                let (mut once, mut twice) = (pixels.clone(), pixels.clone());
                bleed(&mut once, size, step, colors);
                bleed_by_looking_at_all(&mut twice, size, step, colors);
                assert_eq!(once, twice, "{width}x{height} {visible} u16");
                bleed(&mut pixels, size, step, colors);
                let (mut once, mut twice) = (small.clone(), small);
                bleed(&mut once, size, step, colors);
                bleed_by_looking_at_all(&mut twice, size, step, colors);
                assert_eq!(once, twice, "{width}x{height} {visible} u8");
            }
        }
    }

    /// A TIFF of directories one after the other. An entry is a tag, a type
    /// and a value. The last directory leads to the directory with the index
    /// `last_next`, or ends the chain.
    fn tiff(big: bool, pages: &[&[(u16, u16, u32)]], last_next: Option<usize>) -> Vec<u8> {
        let short = |value: u16| {
            if big {
                value.to_be_bytes()
            } else {
                value.to_le_bytes()
            }
        };
        let long = |value: u32| {
            if big {
                value.to_be_bytes()
            } else {
                value.to_le_bytes()
            }
        };
        let size = |entries: &[(u16, u16, u32)]| 2 + entries.len() * 12 + 4;
        let at = |index: usize| 8 + pages[..index].iter().map(|page| size(page)).sum::<usize>();
        let mut bytes = if big {
            b"MM\0*".to_vec()
        } else {
            b"II*\0".to_vec()
        };
        bytes.extend_from_slice(&long(8));
        for (index, entries) in pages.iter().enumerate() {
            bytes.extend_from_slice(&short(entries.len() as u16));
            for &(tag, kind, value) in *entries {
                bytes.extend_from_slice(&short(tag));
                bytes.extend_from_slice(&short(kind));
                bytes.extend_from_slice(&long(1));
                if kind == 3 {
                    bytes.extend_from_slice(&short(value as u16));
                    bytes.extend_from_slice(&[0, 0]);
                } else {
                    bytes.extend_from_slice(&long(value));
                }
            }
            let next = match (index + 1 < pages.len(), last_next) {
                (true, _) => at(index + 1),
                (false, Some(target)) => at(target),
                (false, None) => 0,
            };
            bytes.extend_from_slice(&long(next as u32));
        }
        bytes
    }

    #[test]
    fn tiff_files_with_several_pages_are_refused_and_thumbnails_are_not_pages() {
        let dir = temp_dir("tiff");
        let path = dir.join("a.tiff");
        let page: &[(u16, u16, u32)] = &[(256, 3, 8), (257, 3, 8)];
        let marked = |tag, value| [(tag, 4, value), (256, 3, 8)];
        let refused = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            inspect(&path).map_err(|err| err.to_string())
        };
        let message = "TIFF files with several pages cannot be upscaled.".to_string();
        for big in [false, true] {
            assert_eq!(refused(&tiff(big, &[page], None)), Ok(false));
            assert_eq!(
                refused(&tiff(big, &[page, page], None)),
                Err(message.clone())
            );
            // A thumbnail (reduced resolution), a mask and the old kind.
            for (tag, value) in [(254, 1), (254, 4), (254, 5), (255, 2)] {
                let thumbnail = marked(tag, value);
                assert_eq!(refused(&tiff(big, &[page, &thumbnail], None)), Ok(false));
                assert_eq!(refused(&tiff(big, &[&thumbnail, page], None)), Ok(false));
            }
            // A page that is only marked as a page of a set is still a page.
            let page_of_set = marked(254, 2);
            assert_eq!(
                refused(&tiff(big, &[page, &page_of_set], None)),
                Err(message.clone())
            );
            // Chains that lead back: one page that names itself is one page.
            assert_eq!(refused(&tiff(big, &[page], Some(0))), Ok(false));
            assert_eq!(
                refused(&tiff(big, &[page, page], Some(1))),
                Err(message.clone())
            );
            let thumbnail = marked(254, 1);
            assert_eq!(refused(&tiff(big, &[page, &thumbnail], Some(0))), Ok(false));
            // Cut in the middle of a directory, or of the first one.
            let two = tiff(big, &[page, page], None);
            let second = 8 + 2 + 2 * 12 + 4;
            assert_eq!(refused(&two[..second + 10]), Ok(false));
            assert_eq!(refused(&two[..second + 2]), Ok(false));
            assert_eq!(refused(&two[..20]), Ok(false));
            assert_eq!(refused(&two[..6]), Ok(false));
        }
        // The long chain of thumbnails ends at 64 directories.
        let thumbnail = marked(254, 1);
        let many: Vec<&[(u16, u16, u32)]> = std::iter::repeat_n(&thumbnail[..], 70).collect();
        assert_eq!(refused(&tiff(false, &many, Some(0))), Ok(false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_jpeg_with_another_name_stays_lossy() {
        let dir = temp_dir("jpeg-lossy");
        let path = dir.join("photo.webp");
        noisy(16, 16, 8)
            .save_with_format(&path, image::ImageFormat::Jpeg)
            .unwrap();
        assert!(inspect(&path).unwrap());
        assert!(prepare(&path, "webp", Scale::Two).unwrap());
        noisy(16, 16, 8)
            .save_with_format(&path, image::ImageFormat::Png)
            .unwrap();
        assert!(!inspect(&path).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_picture_is_read_ahead_unless_a_gif_is_made_of_a_gif() {
        let dir = temp_dir("read-ahead");
        let (png, gif) = (dir.join("a.png"), dir.join("a.gif"));
        noisy(10, 6, 8).save(&png).unwrap();
        write_gif(&gif, &[([1, 2, 3], 5)], false, ::gif::Repeat::Infinite);
        let read = read_ahead(&png, "webp").unwrap().unwrap();
        assert_eq!((read.image.width(), read.image.height()), (10, 6));
        assert!(read_ahead(&gif, "gif").is_none());
        assert!(read_ahead(&gif, "png").is_some());
        let missing = read_ahead(&dir.join("none.png"), "png").unwrap();
        let message = missing.err().unwrap().to_string();
        assert!(message.starts_with("Could not read image "), "{message}");
        assert_eq!(
            read_error(&png).to_string(),
            format!("Could not read image {}", png.display())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
