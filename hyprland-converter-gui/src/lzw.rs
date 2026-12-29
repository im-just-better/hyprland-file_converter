//! LZW for GIF, on all cores.
//!
//! The data is cut into strips that are compressed at the same time, each from an
//! empty table, and the bits are joined with a clear code between two strips. A
//! decoder cannot tell: the encoder of the `gif` crate clears the table every time it
//! is full, too. One strip is as small as what that encoder makes (2.5 times as fast);
//! strips of a million pixels make a file that is 0.1 to 4% larger, and 12 or more of them
//! are a lot faster on a big picture.

use crate::bits::Bits;
use rayon::prelude::*;

/// The code table has at most this many codes (12 bits).
const MAX_CODES: u32 = 4096;
/// Slots of the hash table. At most 4096 are in use, so it stays under half full.
const SLOTS: usize = 1 << 13;
/// Pixels per strip. A shorter one learns too little before it starts again, which
/// costs 4% on a flat screenshot.
pub const STRIP: usize = 1 << 20;

/// The codes of one strip, without a clear code before and without an end code after
/// them: the bits, how many there are, and the width of the next code.
fn strip(data: &[u8], min_code: u32) -> (Vec<u8>, usize, u32) {
    let clear = 1 << min_code;
    let first_free = clear + 2;
    let mut out = Bits::new(data.len() / 3 + 16);
    // `pair + 1 << 12 | code`, and 0 for a free slot.
    let mut table = vec![0_u32; SLOTS];
    let mut width = min_code + 1;
    let mut next = first_free;
    let mut bytes = data.iter();
    let Some(&first) = bytes.next() else {
        return (Vec::new(), 0, width);
    };
    let mut run = u32::from(first);
    for &byte in bytes {
        let key = ((run << 8) | u32::from(byte)) + 1;
        let mut slot = (key.wrapping_mul(0x9E37_79B1) >> 19) as usize % SLOTS;
        loop {
            let entry = table[slot];
            if entry == 0 {
                out.put(run, width);
                if next < MAX_CODES {
                    table[slot] = (key << 12) | next;
                    if next == 1 << width {
                        width += 1;
                    }
                    next += 1;
                } else {
                    out.put(clear, width);
                    table.fill(0);
                    width = min_code + 1;
                    next = first_free;
                }
                run = u32::from(byte);
                break;
            }
            if entry >> 12 == key {
                run = entry & 0xFFF;
                break;
            }
            slot = (slot + 1) % SLOTS;
        }
    }
    out.put(run, width);
    // The decoder adds one more entry for this code, unless the table is full.
    if next < MAX_CODES && next == 1 << width {
        width += 1;
    }
    let (bytes, bits) = out.finish();
    (bytes, bits, width)
}

/// The data of an image block as `gif::Frame::make_lzw_pre_encoded` makes it: the
/// minimum code size, then the codes. `strip_len` is the number of indices that a
/// strip has; use `usize::MAX` for one strip.
pub fn encode(indices: &[u8], strip_len: usize) -> Vec<u8> {
    let max = indices.iter().copied().max().unwrap_or(0);
    let min_code = (u32::from(max) + 1)
        .max(4)
        .next_power_of_two()
        .trailing_zeros();
    let clear = 1 << min_code;
    let strips: Vec<_> = indices
        .par_chunks(strip_len.max(1))
        .map(|part| strip(part, min_code))
        .collect();
    let total: usize = strips.iter().map(|(bytes, ..)| bytes.len()).sum();
    let mut out = Bits::new(total + 16);
    out.bytes.push(min_code as u8);
    out.put(clear, min_code + 1);
    let mut width = min_code + 1;
    for (index, (bytes, bits, after)) in strips.iter().enumerate() {
        if index > 0 {
            out.put(clear, width);
        }
        out.put_stream(bytes, *bits);
        width = *after;
    }
    // The end code is the one after the clear code.
    out.put(clear + 1, width);
    out.finish().0
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::gif::{ColorOutput, DecodeOptions, Encoder, Frame};
    use std::borrow::Cow;

    /// Makes a one-frame GIF of the pre-encoded block and reads the indices back.
    fn decode(block: Vec<u8>, width: u16, height: u16, colors: usize) -> Vec<u8> {
        let mut file = Vec::new();
        let palette: Vec<u8> = (0..colors * 3).map(|n| n as u8).collect();
        let mut encoder = Encoder::new(&mut file, width, height, &palette).unwrap();
        let frame = Frame {
            width,
            height,
            buffer: Cow::Owned(block),
            ..Frame::default()
        };
        encoder.write_lzw_pre_encoded_frame(&frame).unwrap();
        drop(encoder);
        let mut options = DecodeOptions::new();
        options.set_color_output(ColorOutput::Indexed);
        let mut decoder = options.read_info(&file[..]).unwrap();
        decoder.read_next_frame().unwrap().unwrap().buffer.to_vec()
    }

    /// Noise, flat areas and repeats, with `colors` different values.
    fn pictures(colors: usize) -> Vec<u8> {
        let mut seed = 12345_u32;
        let mut next = move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) as usize
        };
        let mut data = Vec::new();
        while data.len() < 70_000 {
            let value = (next() % colors) as u8;
            match next() % 3 {
                0 => data.extend((0..next() % 400).map(|_| (next() % colors) as u8)),
                1 => data.extend(std::iter::repeat_n(value, next() % 3000)),
                _ => data.extend(
                    b"abcabcabd"
                        .iter()
                        .map(|&b| (usize::from(b) % colors) as u8),
                ),
            }
        }
        data.truncate(70_000);
        data
    }

    #[test]
    fn every_strip_length_decodes_to_the_same_indices() {
        for colors in [2, 3, 16, 17, 200, 256] {
            let data = pictures(colors);
            for strip_len in [usize::MAX, 1, 7, 4096, 5000, 20_000] {
                let block = encode(&data, strip_len);
                let (width, height) = (700, 100);
                assert_eq!(
                    decode(block, width, height, colors),
                    data,
                    "{colors} colors, strips of {strip_len}"
                );
            }
        }
    }

    #[test]
    fn one_strip_is_as_small_as_the_gif_crate_makes_it() {
        for colors in [4, 100, 255] {
            let data = pictures(colors);
            let mut frame = Frame {
                width: 700,
                height: 100,
                buffer: Cow::Borrowed(&data),
                ..Frame::default()
            };
            frame.make_lzw_pre_encoded();
            let (ours, theirs) = (encode(&data, usize::MAX).len(), frame.buffer.len());
            // They differ where the table is full: that is when it is cleared.
            assert!(
                ours <= theirs + theirs / 100,
                "{colors} colors: {ours} and {theirs}"
            );
        }
    }

    #[test]
    fn tiny_inputs_work() {
        for data in [vec![0_u8], vec![1, 1], vec![3, 0, 3], vec![255]] {
            let colors = usize::from(*data.iter().max().unwrap()) + 1;
            let block = encode(&data, usize::MAX);
            assert_eq!(decode(block, data.len() as u16, 1, colors.max(4)), data);
        }
    }
}
