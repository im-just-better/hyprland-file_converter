//! GIF encoding on all cores.
//!
//! A GIF has at most 256 colors. Finding the best one for every pixel is what
//! takes encoders so long; here it is looked up in a table that is calculated
//! once per file.

use crate::lzw;
use ::gif::{Encoder, Frame, Repeat};
use anyhow::{Context, Result, bail};
use image::RgbaImage;
use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Write;

pub type Rgb = [u8; 3];

/// Pixels to choose the colors from. More take longer without looking better.
const SAMPLES: usize = 300_000;
/// Colors are looked up by the upper bits of each channel.
const BITS: u32 = 6;
/// The index for transparent pixels, next to 255 colors.
pub const TRANSPARENT: u8 = 255;
/// Pixels with less alpha are transparent, the others solid. Soft shadows would
/// turn into dark blobs if the faintest pixel counted.
pub const HALF: u8 = 128;

/// The colors of a file and the closest one to any other color.
pub struct Palette {
    colors: Vec<Rgb>,
    nearest: Vec<u8>,
}

impl Palette {
    /// Chooses 255 colors. `pixel` returns one of `count` pixels, or `None` for
    /// a transparent one.
    pub fn choose(count: usize, pixel: impl Fn(usize) -> Option<Rgb>) -> Self {
        // Multiplying by the golden ratio scatters the samples evenly.
        let scattered = |n: usize| {
            let hash = (n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            ((u128::from(hash) * count as u128) >> 64) as usize
        };
        let samples: Vec<u8> = (0..count.min(SAMPLES))
            .filter_map(|n| pixel(if count <= SAMPLES { n } else { scattered(n) }))
            .flat_map(|[r, g, b]| [r, g, b, 255])
            .collect();
        let quantizer = color_quant::NeuQuant::new(1, 255, &samples);
        Self::new(quantizer.color_map_rgb().as_chunks::<3>().0.to_vec())
    }

    fn new(colors: Vec<Rgb>) -> Self {
        let side = 1_usize << BITS;
        // The middle of all values with the same upper bits.
        let middle = |value: usize| ((value << (8 - BITS)) + (1 << (7 - BITS))) as i32;
        let nearest = (0..side * side * side)
            .into_par_iter()
            .with_min_len(4096)
            .map(|cell| {
                let [r, g, b] = [cell / side / side, cell / side % side, cell % side].map(middle);
                let distance = |color: &Rgb| {
                    let [x, y, z] = color.map(i32::from);
                    (x - r).pow(2) + (y - g).pow(2) + (z - b).pow(2)
                };
                let closest = colors.iter().enumerate().min_by_key(|(_, c)| distance(c));
                closest.map_or(0, |(index, _)| index as u8)
            })
            .collect();
        Self { colors, nearest }
    }

    pub fn index(&self, color: Rgb) -> u8 {
        let [r, g, b] = color.map(|value| usize::from(value >> (8 - BITS)));
        self.nearest[r << (2 * BITS) | g << BITS | b]
    }

    /// As stored in the file, with room for the transparent index.
    pub fn bytes(&self) -> Vec<u8> {
        let mut bytes = self.colors.as_flattened().to_vec();
        bytes.resize(256 * 3, 0);
        bytes
    }
}

/// Writes a picture as a single frame.
pub fn write_still(image: &RgbaImage, output: impl Write) -> Result<()> {
    let (width, height) = dimensions(image.width(), image.height())?;
    let pixels = image.as_raw().as_chunks::<4>().0;
    let transparent = pixels.par_iter().any(|pixel| pixel[3] < HALF);

    let (palette, buffer) = if let Some(colors) = few_colors(pixels) {
        // Drawings keep their exact colors.
        let indices: HashMap<Rgb, u8> = colors.iter().copied().zip(0..).collect();
        let mut buffer = vec![TRANSPARENT; pixels.len()];
        let rows = buffer.par_chunks_mut(usize::from(width));
        rows.zip(pixels.par_chunks(usize::from(width)))
            .for_each(|(out, row)| {
                let mut last = ([0; 4], TRANSPARENT);
                for (out, pixel) in out.iter_mut().zip(row) {
                    if *pixel != last.0 {
                        last = (*pixel, opaque(pixel).map_or(TRANSPARENT, |c| indices[&c]));
                    }
                    *out = last.1;
                }
            });
        let mut bytes = colors.as_flattened().to_vec();
        if transparent {
            bytes.resize(256 * 3, 0);
        }
        (bytes, buffer)
    } else {
        let palette = Palette::choose(pixels.len(), |index| opaque(&pixels[index]));
        let index = |pixel| opaque(pixel).map_or(TRANSPARENT, |color| palette.index(color));
        (
            palette.bytes(),
            pixels
                .par_iter()
                .with_min_len(1 << 16)
                .map(index)
                .collect::<Vec<u8>>(),
        )
    };

    let mut encoder = Encoder::new(output, width, height, &palette)?;
    encoder.write_lzw_pre_encoded_frame(&Frame {
        width,
        height,
        buffer: Cow::Owned(lzw::encode(&buffer, lzw::STRIP)),
        transparent: transparent.then_some(TRANSPARENT),
        ..Default::default()
    })?;
    encoder.into_inner()?.flush()?;
    Ok(())
}

fn opaque(&[r, g, b, alpha]: &[u8; 4]) -> Option<Rgb> {
    (alpha >= HALF).then_some([r, g, b])
}

/// All colors of a picture that has at most 255.
fn few_colors(pixels: &[[u8; 4]]) -> Option<Vec<Rgb>> {
    let mut colors = Vec::new();
    let mut known = std::collections::HashSet::new();
    let mut last = None;
    for color in pixels.iter().filter_map(opaque) {
        if last != Some(color) && known.insert(color) {
            if colors.len() == usize::from(TRANSPARENT) {
                return None;
            }
            colors.push(color);
        }
        last = Some(color);
    }
    Some(colors)
}

/// Writes an endless animation. Every frame has `width` × `height` pixels.
pub fn write_clip(
    (width, height): (u32, u32),
    frames: Vec<Vec<u8>>,
    fps: u32,
    output: impl Write,
) -> Result<()> {
    let (width, height) = dimensions(width, height)?;
    let size = usize::from(width) * usize::from(height);
    let palette = Palette::choose(size * frames.len(), |index| {
        Some(frames[index / size].as_chunks::<3>().0[index % size])
    });
    // Each frame is freed as soon as it is dithered, which lowers the peak.
    let pictures: Vec<Vec<u8>> = frames
        .into_par_iter()
        .map(|frame| dither(&frame, usize::from(width), &palette))
        .collect();

    let encoded: Vec<Frame> = pictures
        .par_iter()
        .enumerate()
        .map(|(index, picture)| {
            let previous = index.checked_sub(1).map(|index| pictures[index].as_slice());
            let mut frame = changes(previous, picture, usize::from(width));
            // Delays are hundredths of a second, so spread the rounding.
            let time = |index: usize| (index * 100 + fps as usize / 2) / fps as usize;
            frame.delay = (time(index + 1) - time(index)) as u16;
            frame.make_lzw_pre_encoded();
            frame
        })
        .collect();

    let mut encoder = Encoder::new(output, width, height, &palette.bytes())?;
    encoder.set_repeat(Repeat::Infinite)?;
    for frame in &encoded {
        encoder.write_lzw_pre_encoded_frame(frame)?;
    }
    encoder.into_inner()?.flush()?;
    Ok(())
}

/// Picks the colors of a frame. A fixed pattern hides the steps between them,
/// and keeps still areas still.
pub fn dither(frame: &[u8], width: usize, palette: &Palette) -> Vec<u8> {
    let pattern: [[i16; 8]; 8] = std::array::from_fn(|y| {
        std::array::from_fn(|x| {
            // The 8 × 8 Bayer matrix, reduced to -4..4.
            let (p, q) = (x, x ^ y);
            let bit = |value: usize, from: usize, to: usize| (value >> from & 1) << to;
            let value = bit(p, 2, 0)
                | bit(q, 2, 1)
                | bit(p, 1, 2)
                | bit(q, 1, 3)
                | bit(p, 0, 4)
                | bit(q, 0, 5);
            (value >> 3) as i16 - 4
        })
    });
    let rows = frame.as_chunks::<3>().0.chunks_exact(width);
    rows.enumerate()
        .flat_map(|(y, row)| {
            let pattern = &pattern[y % 8];
            row.iter().enumerate().map(move |(x, color)| {
                let shift = pattern[x % 8];
                palette.index(color.map(|value| (i16::from(value) + shift).clamp(0, 255) as u8))
            })
        })
        .collect()
}

/// The smallest frame that turns one picture into the next.
pub fn changes(previous: Option<&[u8]>, picture: &[u8], width: usize) -> Frame<'static> {
    let Some(previous) = previous else {
        return Frame {
            width: width as u16,
            height: (picture.len() / width) as u16,
            buffer: Cow::Owned(picture.to_vec()),
            ..Default::default()
        };
    };
    let (mut left, mut right, mut top, mut bottom) = (width, 0, usize::MAX, 0);
    let rows = previous
        .chunks_exact(width)
        .zip(picture.chunks_exact(width));
    for (y, (old, new)) in rows.enumerate() {
        let differs = |(old, new): (&u8, &u8)| old != new;
        if let Some(first) = old.iter().zip(new).position(differs) {
            let last = old.iter().zip(new).rposition(differs).unwrap_or(first);
            (left, right) = (left.min(first), right.max(last + 1));
            (top, bottom) = (top.min(y), y + 1);
        }
    }
    if bottom == 0 {
        // Nothing moved, but the frame still has to take up its time.
        (left, right, top, bottom) = (0, 1, 0, 1);
    }
    let buffer = (top..bottom)
        .flat_map(|y| y * width + left..y * width + right)
        .map(|index| match picture[index] {
            same if same == previous[index] => TRANSPARENT,
            new => new,
        })
        .collect();
    Frame {
        left: left as u16,
        top: top as u16,
        width: (right - left) as u16,
        height: (bottom - top) as u16,
        buffer: Cow::Owned(buffer),
        transparent: Some(TRANSPARENT),
        ..Default::default()
    }
}

fn dimensions(width: u32, height: u32) -> Result<(u16, u16)> {
    if width == 0 || height == 0 {
        bail!("The picture is empty.");
    }
    let side = |value| u16::try_from(value).context("The picture is too large for a GIF.");
    Ok((side(width)?, side(height)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{AnimationDecoder, Rgba, codecs::gif::GifDecoder};
    use std::io::Cursor;

    fn decode(bytes: &[u8]) -> Vec<image::Frame> {
        let decoder = GifDecoder::new(Cursor::new(bytes)).unwrap();
        decoder.into_frames().collect_frames().unwrap()
    }

    #[test]
    fn drawings_keep_exact_colors_and_transparency() {
        let image = RgbaImage::from_fn(40, 10, |x, y| match (x, y) {
            (0..10, _) => Rgba([9, 9, 9, 0]),
            _ => Rgba([x as u8 * 5, y as u8, 3, 255]),
        });
        let few = image::imageops::crop_imm(&image, 0, 0, 30, 10).to_image();
        let mut bytes = Vec::new();
        write_still(&few, &mut bytes).unwrap();
        let result = decode(&bytes)[0].buffer().clone();
        for (x, y, pixel) in few.enumerate_pixels() {
            if pixel[3] == 0 {
                assert_eq!(result.get_pixel(x, y)[3], 0);
            } else {
                assert_eq!(result.get_pixel(x, y), pixel);
            }
        }
    }

    #[test]
    fn faint_pixels_are_transparent_and_strong_ones_solid() {
        let image = RgbaImage::from_fn(4, 1, |x, _| {
            Rgba([200, 10, 10, [0, 127, 128, 255][x as usize]])
        });
        let mut bytes = Vec::new();
        write_still(&image, &mut bytes).unwrap();
        let result = decode(&bytes)[0].buffer().clone();
        let alphas: Vec<u8> = result.pixels().map(|pixel| pixel[3]).collect();
        assert_eq!(alphas, [0, 0, 255, 255]);
    }

    #[test]
    fn photos_keep_similar_colors_and_transparency() {
        let image = RgbaImage::from_fn(256, 256, |x, y| {
            Rgba([x as u8, y as u8, 100, if x < 16 { 0 } else { 255 }])
        });
        let mut bytes = Vec::new();
        write_still(&image, &mut bytes).unwrap();
        let result = decode(&bytes)[0].buffer().clone();
        for (x, y, pixel) in image.enumerate_pixels() {
            let found = result.get_pixel(x, y);
            assert_eq!(found[3], pixel[3]);
            if pixel[3] != 0 {
                assert!(
                    (0..3).all(|i| pixel[i].abs_diff(found[i]) < 30),
                    "{pixel:?} {found:?}"
                );
            }
        }
    }

    #[test]
    fn clips_show_every_frame_in_full() {
        let (width, height) = (40, 20);
        // A bright bar moves, then rests for a frame.
        let frames: Vec<Vec<u8>> = [0, 8, 16, 16]
            .iter()
            .map(|bar| {
                (0..width * height)
                    .flat_map(|index| match index % width {
                        x if (*bar..bar + 8).contains(&x) => [250, 250, 250],
                        x => [x as u8 * 4, 0, 40],
                    })
                    .collect()
            })
            .collect();
        let mut bytes = Vec::new();
        write_clip(
            (width as u32, height as u32),
            frames.clone(),
            12,
            &mut bytes,
        )
        .unwrap();
        let shown = decode(&bytes);
        assert_eq!(shown.len(), 4);
        let delays: u32 = shown.iter().map(|f| f.delay().numer_denom_ms().0).sum();
        assert_eq!(delays, 330);
        for (shown, frame) in shown.iter().zip(&frames) {
            for (found, pixel) in shown.buffer().pixels().zip(frame.as_chunks::<3>().0) {
                assert_eq!(found[3], 255);
                assert!(
                    (0..3).all(|i| found[i].abs_diff(pixel[i]) < 30),
                    "{found:?} {pixel:?}"
                );
            }
        }
    }
}
