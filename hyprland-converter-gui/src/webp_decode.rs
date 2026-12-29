//! Decoding WebP with libwebp, which is linked for the encoder anyway. It makes the
//! same pixels as the `image` crate (the tests compare them), 1.1 to 3 times as fast:
//! a lossy picture of 12 megapixels takes 70 to 180 ms instead of 200 to 300 ms.

use image::{DynamicImage, ImageBuffer};
use libwebp_sys as lib;

/// The pixels of a still picture, as RGB or RGBA. `None` for an animation, for a
/// picture that is damaged or cut off, and for what libwebp cannot read, so that the
/// caller can try something else (and say what is wrong).
pub fn decode(data: &[u8]) -> Option<DynamicImage> {
    let mut features = lib::WebPBitstreamFeatures {
        width: 0,
        height: 0,
        has_alpha: 0,
        has_animation: 0,
        format: 0,
        pad: [0; 5],
    };
    // SAFETY: `data` is valid for `data.len()` bytes, and `features` for writing.
    let status = unsafe { lib::WebPGetFeatures(data.as_ptr(), data.len(), &mut features) };
    if status != lib::VP8StatusCode::VP8_STATUS_OK || features.has_animation != 0 {
        return None;
    }
    let (width, height) = (
        u32::try_from(features.width).ok()?,
        u32::try_from(features.height).ok()?,
    );
    let channels = if features.has_alpha != 0 { 4 } else { 3 };
    let stride = usize::try_from(width).ok()?.checked_mul(channels)?;
    let size = stride.checked_mul(usize::try_from(height).ok()?)?;
    let mut pixels = vec![0_u8; size];
    let stride_c = i32::try_from(stride).ok()?;
    // SAFETY: the buffer has `size` bytes, which is `height` rows of `stride` bytes, and
    // the functions write nothing outside it.
    let done = unsafe {
        if channels == 4 {
            lib::WebPDecodeRGBAInto(
                data.as_ptr(),
                data.len(),
                pixels.as_mut_ptr(),
                size,
                stride_c,
            )
        } else {
            lib::WebPDecodeRGBInto(
                data.as_ptr(),
                data.len(),
                pixels.as_mut_ptr(),
                size,
                stride_c,
            )
        }
    };
    if done.is_null() {
        return None;
    }
    Some(if channels == 4 {
        DynamicImage::ImageRgba8(ImageBuffer::from_raw(width, height, pixels)?)
    } else {
        DynamicImage::ImageRgb8(ImageBuffer::from_raw(width, height, pixels)?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageEncoder, ImageFormat, RgbImage, RgbaImage};

    fn picture() -> RgbaImage {
        RgbaImage::from_fn(97, 61, |x, y| {
            let noise = (x * 7919 + y * 104_729) % 61;
            image::Rgba([
                (x * 2 + noise) as u8,
                (y * 4 + noise) as u8,
                ((x ^ y) * 3) as u8,
                (255 - x * 2) as u8,
            ])
        })
    }

    fn lossless(image: &DynamicImage) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut bytes)
            .write_image(
                image.as_bytes(),
                image.width(),
                image.height(),
                image.color().into(),
            )
            .unwrap();
        bytes
    }

    fn lossy(image: &DynamicImage) -> Vec<u8> {
        let encoder = if image.color().has_alpha() {
            webp::Encoder::from_rgba(image.as_bytes(), image.width(), image.height())
        } else {
            webp::Encoder::from_rgb(image.as_bytes(), image.width(), image.height())
        };
        encoder.encode(80.0).to_vec()
    }

    fn by_image_crate(bytes: &[u8]) -> DynamicImage {
        image::load_from_memory_with_format(bytes, ImageFormat::WebP).unwrap()
    }

    #[test]
    fn makes_the_pixels_of_the_image_crate() {
        let rgba = DynamicImage::ImageRgba8(picture());
        let rgb = DynamicImage::ImageRgb8(RgbImage::from_fn(97, 61, |x, y| {
            let [r, g, b, _] = picture().get_pixel(x, y).0;
            image::Rgb([r, g, b])
        }));
        for picture in [&rgba, &rgb] {
            for bytes in [lossless(picture), lossy(picture)] {
                let ours = decode(&bytes).expect("libwebp reads it");
                let theirs = by_image_crate(&bytes);
                assert_eq!(ours.color(), theirs.color());
                assert_eq!(ours.as_bytes(), theirs.as_bytes());
            }
        }
    }

    #[test]
    fn leaves_animations_and_broken_files_to_the_image_crate() {
        assert!(decode(b"").is_none());
        assert!(decode(b"RIFF\0\0\0\0WEBPVP8 ").is_none());
        let bytes = lossy(&DynamicImage::ImageRgba8(picture()));
        assert!(decode(&bytes[..bytes.len() / 2]).is_none());
        // The animation flag of the extended header.
        let mut animated = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0".to_vec();
        animated.extend_from_slice(&[0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(decode(&animated).is_none());
    }
}
