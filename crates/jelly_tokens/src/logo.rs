use std::io::Cursor;

use image::codecs::webp::WebPEncoder;
use image::imageops::{self, FilterType};
use image::{
    ColorType, DynamicImage, ImageDecoder as _, ImageEncoder as _, ImageReader, Limits, Rgba,
    RgbaImage,
};
use jelly_core::TokenLogo;

use crate::error::LogoError;

pub(crate) const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;

/// Twice the largest size a logo is shown at.
const EDGE: u32 = 96;

/// Past any real logo, and small enough that a crafted file can't take much memory.
const MAX_SOURCE_EDGE: u32 = 4_096;
const MAX_DECODED_BYTES: u64 = 128 * 1024 * 1024;

const FALLBACK_COLOR: [u8; 3] = [0x71, 0x71, 0x7a];

/// Redraws any supported image as a small square. Drawing its own output again changes nothing.
pub fn draw(bytes: &[u8]) -> Result<TokenLogo, LogoError> {
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(LogoError::TooLarge);
    }
    let image = square(decode(bytes).ok_or(LogoError::Unreadable)?);
    let mut webp = Vec::new();
    WebPEncoder::new_lossless(&mut webp)
        .write_image(image.as_raw(), image.width(), image.height(), ColorType::Rgba8.into())
        .map_err(|_| LogoError::Unreadable)?;
    let [red, green, blue] = main_color(&image).unwrap_or(FALLBACK_COLOR);
    Ok(TokenLogo { webp, color: format!("#{red:02x}{green:02x}{blue:02x}") })
}

/// Reads the first frame of an animation, turned the way its camera held it.
fn decode(bytes: &[u8]) -> Option<DynamicImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_EDGE);
    limits.max_image_height = Some(MAX_SOURCE_EDGE);
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder.orientation().ok()?;
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    Some(image)
}

/// A photo fills the square and loses its sides. A shape on a clear ground keeps all of itself.
fn square(image: DynamicImage) -> RgbaImage {
    let source = image.into_rgba8();
    let is_opaque = source.pixels().all(|pixel| pixel.0[3] == u8::MAX);
    let (width, height) = source.dimensions();
    let edge = if is_opaque { width.min(height) } else { width.max(height) };
    let framed = if width == height {
        source
    } else {
        let mut framed = RgbaImage::new(edge, edge);
        let offset = |side: u32| (i64::from(edge) - i64::from(side)) / 2;
        imageops::replace(&mut framed, &source, offset(width), offset(height));
        framed
    };
    if edge <= EDGE { framed } else { imageops::resize(&framed, EDGE, EDGE, FilterType::Lanczos3) }
}

/// The most common hue, or the most common shade of a logo with none.
fn main_color(image: &RgbaImage) -> Option<[u8; 3]> {
    const BUCKETS: usize = 512;
    let mut sums = vec![[0_u64; 4]; BUCKETS];
    for &Rgba([red, green, blue, alpha]) in image.pixels() {
        if alpha < 128 {
            continue;
        }
        let channels = [red, green, blue];
        let spread = channels.iter().max()? - channels.iter().min()?;
        // A colored pixel outweighs the white or black ground behind it.
        let weight = 1 + u64::from(spread);
        let bucket = channels.iter().fold(0, |at, channel| (at << 3) | usize::from(channel >> 5));
        let sum = &mut sums[bucket];
        for (total, channel) in sum.iter_mut().zip(channels) {
            *total += weight * u64::from(channel);
        }
        sum[3] += weight;
    }
    let [red, green, blue, weight] = sums.into_iter().max_by_key(|sum| sum[3])?;
    let mean = |total: u64| u8::try_from(total.checked_div(weight)?).ok();
    Some([mean(red)?, mean(green)?, mean(blue)?])
}

#[cfg(test)]
pub(crate) fn sample() -> Vec<u8> {
    tests::png(200, 200, |_, _| [0, 84, 250, 255])
}

#[cfg(test)]
mod tests {
    use image::ImageFormat;

    use super::*;

    pub(super) fn png(width: u32, height: u32, at: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        encoded(width, height, ImageFormat::Png, at)
    }

    fn encoded(
        width: u32,
        height: u32,
        format: ImageFormat,
        at: impl Fn(u32, u32) -> [u8; 4],
    ) -> Vec<u8> {
        let image = RgbaImage::from_fn(width, height, |x, y| Rgba(at(x, y)));
        let mut bytes = Cursor::new(Vec::new());
        let image = DynamicImage::ImageRgba8(image);
        if format == ImageFormat::Jpeg {
            image.to_rgb8().write_to(&mut bytes, format).unwrap();
        } else {
            image.write_to(&mut bytes, format).unwrap();
        }
        bytes.into_inner()
    }

    fn drawn(logo: &TokenLogo) -> RgbaImage {
        assert!(logo.webp.starts_with(b"RIFF") && &logo.webp[8..12] == b"WEBP");
        image::load_from_memory(&logo.webp).unwrap().to_rgba8()
    }

    #[test]
    fn every_supported_format_comes_out_as_one_small_square() {
        for format in [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::WebP, ImageFormat::Gif] {
            let logo = draw(&encoded(640, 640, format, |_, _| [0, 84, 250, 255])).unwrap();
            assert_eq!(drawn(&logo).dimensions(), (96, 96), "{format:?}");
            assert!(logo.webp.len() < 4_096, "{format:?} takes {} bytes", logo.webp.len());
        }
    }

    #[test]
    fn a_drawn_logo_drawn_again_is_the_same_logo() {
        let channel = |mixed: u32| u8::try_from(mixed % 256).unwrap();
        let noisy = png(300, 180, |x, y| [channel(x * 7), channel(y * 5), channel(x ^ y), 255]);
        let once = draw(&noisy).unwrap();
        assert_eq!(draw(&once.webp).unwrap(), once);
        let small = draw(&png(32, 32, |_, _| [9, 9, 9, 255])).unwrap();
        assert_eq!(drawn(&small).dimensions(), (32, 32), "nothing is gained by enlarging");
    }

    #[test]
    fn a_photo_is_cropped_and_a_shape_on_a_clear_ground_is_kept_whole() {
        let edges =
            |x: u32| if (100..300).contains(&x) { [0, 0, 255, 255] } else { [255, 0, 0, 255] };
        let photo = drawn(&draw(&png(400, 200, |x, _| edges(x))).unwrap());
        assert!(photo.pixels().all(|pixel| pixel.0[2] > 200), "only the middle is left");

        let wide = png(400, 200, |x, _| if x < 399 { [0, 0, 255, 255] } else { [0; 4] });
        let shape = drawn(&draw(&wide).unwrap());
        assert_eq!(shape.get_pixel(48, 4).0[3], 0, "clear above");
        assert_eq!(shape.get_pixel(2, 48).0, [0, 0, 255, 255], "and whole across");
    }

    #[test]
    fn the_color_is_the_logos_own_and_not_its_ground() {
        let on = |ground: [u8; 4]| {
            png(96, 96, move |x, y| {
                if (30..66).contains(&x) && (30..66).contains(&y) {
                    [230, 40, 30, 255]
                } else {
                    ground
                }
            })
        };
        for ground in [[255, 255, 255, 255], [0, 0, 0, 255], [0, 0, 0, 0]] {
            assert_eq!(draw(&on(ground)).unwrap().color, "#e6281e", "{ground:?}");
        }
        assert_eq!(draw(&png(8, 8, |_, _| [20, 20, 20, 255])).unwrap().color, "#141414");
        assert_eq!(draw(&png(8, 8, |_, _| [0; 4])).unwrap().color, "#71717a", "nothing is drawn");
    }

    #[test]
    fn what_is_no_image_or_too_much_of_one_is_refused() {
        for unreadable in
            [&b""[..], b"<svg xmlns='http://www.w3.org/2000/svg'/>", b"\x89PNG\r\n\x1a\n"]
        {
            assert_eq!(draw(unreadable), Err(LogoError::Unreadable));
        }
        let truncated = sample();
        assert_eq!(draw(&truncated[..truncated.len() / 2]), Err(LogoError::Unreadable));
        assert_eq!(draw(&vec![0; MAX_IMAGE_BYTES + 1]), Err(LogoError::TooLarge));
        let vast = png(4_097, 1, |_, _| [1, 2, 3, 255]);
        assert_eq!(draw(&vast), Err(LogoError::Unreadable), "a small file can hold a vast image");
    }
}
