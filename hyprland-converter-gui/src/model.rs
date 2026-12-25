//! The upscaling network's weights: the files that ncnn reads for the graphics
//! card, and the same numbers as plain floats for the kernels that we wrote
//! ourselves (`upscale_cpu`).

use crate::upscale::Scale;
use anyhow::{Context, Result, bail};

/// ncnn keeps pointers into the weights, so they must live as long as the
/// program, and the file format wants them aligned.
#[repr(C, align(16))]
struct Aligned<T: ?Sized>(T);

static WEIGHTS_2X: &Aligned<[u8]> = &Aligned(*include_bytes!("../assets/models/upscale-2x.bin"));
static WEIGHTS_4X: &Aligned<[u8]> = &Aligned(*include_bytes!("../assets/models/upscale-4x.bin"));
/// The text of a network ends with a zero, as ncnn reads it like a C string.
static PARAMS_2X: &str = concat!(include_str!("../assets/models/upscale-2x.param"), "\0");
static PARAMS_4X: &str = concat!(include_str!("../assets/models/upscale-4x.param"), "\0");

/// The `.bin` file of the network, aligned to 16 bytes.
pub fn weights(scale: Scale) -> &'static [u8] {
    match scale {
        Scale::Two => &WEIGHTS_2X.0,
        Scale::Four => &WEIGHTS_4X.0,
    }
}

/// The `.param` file of the network, with a zero at the end.
pub fn params(scale: Scale) -> &'static str {
    match scale {
        Scale::Two => PARAMS_2X,
        Scale::Four => PARAMS_4X,
    }
}

/// One convolution of 3x3 with its bias, and the PReLU after it.
pub struct Layer {
    pub inputs: usize,
    pub outputs: usize,
    /// `[output][input][row][column]`
    pub kernels: Vec<f32>,
    pub bias: Vec<f32>,
    /// Of the PReLU; empty after the last convolution.
    pub slopes: Vec<f32>,
}

/// The convolutions in the file: 3 to 64, sixteen times 64 to 64, and 64 to the
/// colors of a block of `scale` x `scale` pixels.
const LAYERS: usize = 18;
const WIDTH: usize = 64;
/// Marks weights of 16-bit floats; 0 marks 32-bit ones.
const HALF_TAG: u32 = 0x0130_6B47;

/// The network as plain numbers, read from the file that ncnn gets.
pub fn layers(scale: Scale) -> Result<Vec<Layer>> {
    parse(weights(scale), scale.factor())
}

/// Takes `count` bytes, and skips the padding to 4 that follows them.
fn take<'a>(bytes: &mut &'a [u8], count: usize) -> Result<&'a [u8]> {
    let Some((part, rest)) = bytes.split_at_checked(count.next_multiple_of(4)) else {
        bail!("The network file is cut short.");
    };
    *bytes = rest;
    Ok(&part[..count])
}

fn floats(raw: &[u8]) -> Vec<f32> {
    raw.as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect()
}

fn parse(mut bytes: &[u8], scale: usize) -> Result<Vec<Layer>> {
    let mut layers = Vec::with_capacity(LAYERS);
    for number in 0..LAYERS {
        let last = number == LAYERS - 1;
        let inputs = if number == 0 { 3 } else { WIDTH };
        let outputs = if last { 3 * scale * scale } else { WIDTH };
        let tag = u32::from_le_bytes(take(&mut bytes, 4)?.try_into().context("tag")?);
        let size = inputs * outputs * 9;
        let kernels = match tag {
            HALF_TAG => take(&mut bytes, size * 2)?
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| half(u16::from_le_bytes(*b)))
                .collect(),
            0 => floats(take(&mut bytes, size * 4)?),
            _ => bail!("The network file has weights of an unknown kind."),
        };
        let bias = floats(take(&mut bytes, outputs * 4)?);
        let slopes = if last {
            Vec::new()
        } else {
            floats(take(&mut bytes, WIDTH * 4)?)
        };
        layers.push(Layer {
            inputs,
            outputs,
            kernels,
            bias,
            slopes,
        });
    }
    if !bytes.is_empty() {
        bail!("The network file has more in it than expected.");
    }
    Ok(layers)
}

/// A 16-bit float as a 32-bit one.
pub fn half(bits: u16) -> f32 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = i32::from((bits >> 10) & 31);
    let fraction = f32::from(bits & 1023);
    sign * if exponent == 0 {
        fraction * 2f32.powi(-24)
    } else {
        (1.0 + fraction / 1024.0) * 2f32.powi(exponent - 15)
    }
}

/// The 16-bit float that is nearest to `value`, ties to the even one: what the
/// weights of our own engine are made of. Too large becomes infinite.
pub fn to_half(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let magnitude = bits & 0x7fff_ffff;
    if magnitude > 0x7f80_0000 {
        return sign | 0x7e00;
    }
    // Below the smallest normal number: whole steps of 2^-24.
    if magnitude < 0x3880_0000 {
        let steps = (f32::from_bits(magnitude) * 16_777_216.0).round_ties_even();
        return sign | steps as u16;
    }
    // Move the exponent to the new bias, then round off 13 bits. A carry into
    // the exponent is right; past the largest number it is infinity.
    let moved = magnitude - 0x3800_0000;
    let rounded = (moved + 0xfff + ((moved >> 13) & 1)) >> 13;
    sign | rounded.min(0x7c00) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_networks_parse_with_the_shapes_of_the_model() {
        for scale in [Scale::Two, Scale::Four] {
            let layers = layers(scale).unwrap();
            assert_eq!(layers.len(), 18);
            for (number, layer) in layers.iter().enumerate() {
                let inputs = if number == 0 { 3 } else { 64 };
                let outputs = if number == 17 {
                    3 * scale.factor() * scale.factor()
                } else {
                    64
                };
                assert_eq!((layer.inputs, layer.outputs), (inputs, outputs));
                assert_eq!(layer.kernels.len(), inputs * outputs * 9);
                assert_eq!(layer.bias.len(), outputs);
                assert_eq!(layer.slopes.len(), if number == 17 { 0 } else { 64 });
                assert!(layer.kernels.iter().all(|value| value.is_finite()));
            }
        }
    }

    #[test]
    fn a_file_that_is_cut_or_too_long_is_an_error() {
        let bytes = weights(Scale::Two);
        assert!(parse(bytes, 2).is_ok());
        assert!(parse(&bytes[..bytes.len() - 1], 2).is_err());
        assert!(parse(&bytes[..bytes.len() / 2], 2).is_err());
        assert!(parse(&[], 2).is_err());
        let mut longer = bytes.to_vec();
        longer.extend_from_slice(&[0; 4]);
        assert!(parse(&longer, 2).is_err());
        // The 4x file is not a 2x network.
        assert!(parse(weights(Scale::Four), 2).is_err());
        // An unknown kind of weights.
        let mut odd = bytes.to_vec();
        odd[..4].copy_from_slice(&7_u32.to_le_bytes());
        assert!(parse(&odd, 2).is_err());
    }

    #[test]
    fn the_files_are_aligned_and_the_text_ends_with_a_zero() {
        for scale in [Scale::Two, Scale::Four] {
            assert_eq!(weights(scale).as_ptr() as usize % 16, 0);
            assert!(params(scale).ends_with('\0'));
        }
    }

    #[test]
    fn half_floats_are_read_right() {
        assert_eq!(half(0x0000), 0.0);
        assert_eq!(half(0x3C00), 1.0);
        assert_eq!(half(0xC000), -2.0);
        assert_eq!(half(0x0001), 2f32.powi(-24));
        assert_eq!(half(0x7BFF), 65504.0);
    }

    #[test]
    fn half_floats_go_there_and_back() {
        for bits in 0..=u16::MAX {
            let value = half(bits);
            if bits & 0x7fff > 0x7c00 {
                // Not a number: the infinity formula does not apply.
                continue;
            }
            let back = if bits & 0x7fff == 0x7c00 {
                to_half(f32::from_bits(0x7f80_0000 | u32::from(bits & 0x8000) << 16))
            } else {
                to_half(value)
            };
            assert_eq!(back, bits, "{bits:#06x}");
        }
        assert_eq!(to_half(f32::NAN) & 0x7fff, 0x7e00);
    }

    #[test]
    fn halves_in_between_go_to_the_nearer_and_ties_to_the_even() {
        for bits in (0..0x7bffu16).chain(0x8000..0xfbff) {
            // The next number away from zero.
            let (low, high) = (bits, bits + 1);
            let middle = (half(low) + half(high)) / 2.0;
            let even = if low % 2 == 0 { low } else { high };
            assert_eq!(to_half(middle), even, "{low:#06x}");
            let beyond = f32::from_bits(middle.to_bits() + 1);
            let before = f32::from_bits(middle.to_bits() - 1);
            assert_eq!(to_half(beyond), high, "{low:#06x}");
            assert_eq!(to_half(before), low, "{low:#06x}");
        }
        // Large numbers, tiny ones and signs.
        assert_eq!(to_half(65504.0), 0x7bff);
        assert_eq!(to_half(65519.0), 0x7bff);
        assert_eq!(to_half(65520.0), 0x7c00);
        assert_eq!(to_half(-1e9), 0xfc00);
        assert_eq!(to_half(1e-9), 0);
        assert_eq!(to_half(-1e-9), 0x8000);
        assert_eq!(to_half(2f32.powi(-25)), 0);
        assert_eq!(to_half(2f32.powi(-25) * 1.5), 1);
        assert_eq!(to_half(-0.0), 0x8000);
    }
}
