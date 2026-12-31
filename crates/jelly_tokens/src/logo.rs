use std::io::Cursor;

use image::codecs::webp::WebPEncoder;
use image::imageops::{self, FilterType};
use image::{
    ColorType, DynamicImage, GenericImageView, ImageDecoder as _, ImageEncoder as _, ImageFormat,
    ImageReader, Limits, Rgba, RgbaImage,
};
use jelly_core::TokenLogo;

use crate::error::LogoError;
use crate::webp::{self, Frame, Size};

pub(crate) const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;

/// Twice the largest size a logo is shown at.
const EDGE: u32 = 96;

/// Past any real logo, and small enough that a crafted file can't take much memory.
pub(crate) const MAX_SOURCE_EDGE: u32 = 4_096;
pub(crate) const MAX_DECODED_BYTES: u64 = 128 * 1024 * 1024;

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

fn decode(bytes: &[u8]) -> Option<DynamicImage> {
    let format = image::guess_format(bytes).ok()?;
    if format != ImageFormat::WebP {
        return read(bytes, format);
    }
    let Frame { file, orientation, canvas, left, top } = webp::first_frame(bytes)?;
    let mut image = read(&file, format)?;
    if canvas != (Size { width: image.width(), height: image.height() }) {
        let mut placed = RgbaImage::new(canvas.width, canvas.height);
        imageops::replace(&mut placed, &image.into_rgba8(), left.into(), top.into());
        image = placed.into();
    }
    image.apply_orientation(orientation);
    Some(image)
}

fn read(bytes: &[u8], format: ImageFormat) -> Option<DynamicImage> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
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
    let (width, height) = source.dimensions();
    let framed = if width == height {
        source
    } else {
        let is_opaque = source.pixels().all(|pixel| pixel.0[3] == u8::MAX);
        let edge = if is_opaque { width.min(height) } else { width.max(height) };
        let mut framed = RgbaImage::new(edge, edge);
        let offset = |side: u32| (i64::from(edge) - i64::from(side)) / 2;
        imageops::replace(&mut framed, &source, offset(width), offset(height));
        framed
    };
    if framed.width() <= EDGE {
        return framed;
    }
    let shrunk = imageops::resize(&Weighted(&framed), EDGE, EDGE, FilterType::Lanczos3);
    RgbaImage::from_fn(EDGE, EDGE, |x, y| unweighted(*shrunk.get_pixel(x, y)))
}

/// `resize` ignores alpha, so the unseen color of a clear pixel would tint its neighbors.
struct Weighted<'a>(&'a RgbaImage);

impl GenericImageView for Weighted<'_> {
    type Pixel = Rgba<u16>;

    fn dimensions(&self) -> (u32, u32) {
        self.0.dimensions()
    }

    fn get_pixel(&self, x: u32, y: u32) -> Rgba<u16> {
        let Rgba([red, green, blue, alpha]) = *self.0.get_pixel(x, y);
        Rgba([red, green, blue, u8::MAX].map(|channel| u16::from(channel) * u16::from(alpha)))
    }
}

fn unweighted(Rgba([red, green, blue, alpha]): Rgba<u16>) -> Rgba<u8> {
    const FULL_ALPHA: u32 = 255 * 255;
    let ratio = |part: u16, whole: u32| {
        let rounded = (u32::from(part) * 255 + whole / 2).checked_div(whole).unwrap_or(0);
        u8::try_from(rounded).unwrap_or(u8::MAX)
    };
    let [red, green, blue] = [red, green, blue].map(|channel| ratio(channel, alpha.into()));
    Rgba([red, green, blue, ratio(alpha, FULL_ALPHA)])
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
    use super::*;
    use jelly_core::test_util::{assert_reads_any, changed_bytes};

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

    fn chunk(name: [u8; 4], data: &[u8]) -> Vec<u8> {
        let size = u32::try_from(data.len()).unwrap();
        let mut bytes = [&name, &size.to_le_bytes(), data].concat();
        bytes.resize(bytes.len().next_multiple_of(2), 0);
        bytes
    }

    fn webp(chunks: &[Vec<u8>]) -> Vec<u8> {
        chunk(*b"RIFF", &[b"WEBP".to_vec(), chunks.concat()].concat())
    }

    fn one_pixel_canvas(flags: u8) -> Vec<u8> {
        let mut header = [0; 10];
        header[0] = flags;
        chunk(*b"VP8X", &header)
    }

    /// Zeros decode as a plain image.
    fn lossy_frame(edge: u16) -> Vec<u8> {
        const PARTITION_BYTES: u32 = 64;
        const IS_SHOWN: u32 = 1 << 4;
        let tag = (PARTITION_BYTES << 5) | IS_SHOWN;
        let mut frame = tag.to_le_bytes()[..3].to_vec();
        frame.extend([0x9d, 0x01, 0x2a]);
        frame.extend([edge.to_le_bytes(), edge.to_le_bytes()].concat());
        frame.extend([0; 2 * PARTITION_BYTES as usize]);
        chunk(*b"VP8 ", &frame)
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn peak_memory_bytes() -> u64 {
        use std::{fs, process};

        if cfg!(windows) {
            let query = format!("(Get-Process -Id {}).PeakPagedMemorySize64", process::id());
            let answer = process::Command::new("powershell")
                .args(["-NoProfile", "-Command", &query])
                .output()
                .unwrap();
            String::from_utf8(answer.stdout).unwrap().trim().parse().unwrap()
        } else {
            let status = fs::read_to_string("/proc/self/status").unwrap();
            let peak = status.lines().find_map(|line| line.strip_prefix("VmPeak:")).unwrap();
            1_024 * peak.trim().trim_end_matches(" kB").parse::<u64>().unwrap()
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[track_caller]
    fn assert_takes_little_memory(bytes: &[u8]) {
        let before = peak_memory_bytes();
        let _drawn = draw(bytes);
        let taken = peak_memory_bytes() - before;
        assert!(
            taken <= MAX_DECODED_BYTES,
            "a file of {} bytes may take {MAX_DECODED_BYTES} bytes of memory but took {taken}",
            bytes.len()
        );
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
    fn a_frame_cut_out_of_a_webp_file_looks_as_it_did_in_it() {
        let file = include_bytes!("../tests/fixtures/webp_animation.webp");
        let whole = image::load_from_memory(file).unwrap().into_rgba8();
        assert_eq!(decode(file).unwrap().into_rgba8(), whole);
    }

    #[test]
    fn a_frame_cut_out_of_a_stored_logo_is_the_same_file() {
        let stored = draw(&sample()).unwrap().webp;
        assert_eq!(webp::first_frame(&stored).unwrap().file, stored);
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
        let from_libwebp = include_bytes!("../tests/fixtures/webp_lossless.webp");
        assert_eq!(draw(from_libwebp), Err(LogoError::Unreadable), "only our own may be lossless");
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn bug_metadata_that_claims_to_be_vast_takes_little_memory() {
        const HAS_EXIF: u8 = 0b1000;
        let pixel = draw(&png(1, 1, |_, _| [1, 2, 3, 255])).unwrap().webp[12..].to_vec();
        let claim = [*b"EXIF", u32::MAX.to_le_bytes()].concat();
        assert_takes_little_memory(&webp(&[one_pixel_canvas(HAS_EXIF), pixel, claim]));
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn bug_a_vast_frame_behind_a_small_canvas_takes_little_memory() {
        // RFC 9649, 2.5: a frame's size "is assumed to be the width and height of the canvas".
        const MAX_EDGE: u16 = 0x3fff;
        assert_takes_little_memory(&webp(&[one_pixel_canvas(0), lossy_frame(MAX_EDGE)]));
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn bug_prefix_codes_that_no_pixel_uses_take_little_memory() {
        const HAS_ALPHA: u8 = 0b1_0000;
        // RFC 9649, 3.7.2.2.2: the largest group in use sets how many a file holds. libwebp keeps
        // only those in use, here the last one.
        const GROUPS: usize = 65_536;
        const CODES_PER_GROUP: usize = 5;
        const NO_TRANSFORM_NO_CACHE_BUT_GROUPS: &str = "0 0 1 000";
        const LAST_GROUP: &str = "0 10111111111 10111111111 1000 1000 1000";
        // Lengths of 1 to 9 and twice 10, which fill a table of 1,024 entries.
        const PREFIX_CODE: &str = "0 0101 000000000110110110110110000110001001001001 1 100 1001 \
                                   000 001 010 011 100 101 1100 1101 1110 1111 1111";
        let start = [NO_TRANSFORM_NO_CACHE_BUT_GROUPS, LAST_GROUP].concat();
        let digits = |text: &str| text.replace(' ', "").into_bytes();
        let bits = [digits(&start), digits(PREFIX_CODE).repeat(GROUPS * CODES_PER_GROUP)].concat();
        let mut stream: Vec<u8> = bits
            .chunks(8)
            .map(|eight| eight.iter().rev().fold(0, |byte, digit| (byte << 1) | (digit - b'0')))
            .collect();
        stream.extend([0; 16]);

        let one_pixel = [0x2f, 0, 0, 0, 0];
        let image = chunk(*b"VP8L", &[&one_pixel, &stream[..]].concat());
        assert_takes_little_memory(&webp(&[image]));

        let alpha = chunk(*b"ALPH", &[&[1], &stream[..]].concat());
        assert_takes_little_memory(&webp(&[one_pixel_canvas(HAS_ALPHA), alpha, lossy_frame(1)]));
    }

    #[test]
    fn bug_an_animation_whose_frame_outgrows_its_place_is_refused() {
        const HAS_ALPHA_AND_ANIMATION: u8 = 0b1_0010;
        let one_pixel_place = vec![0; 16];
        let one_opaque_pixel = chunk(*b"ALPH", &[0, 255]);
        let frame = [one_pixel_place, one_opaque_pixel, lossy_frame(16)].concat();
        let animation = webp(&[
            one_pixel_canvas(HAS_ALPHA_AND_ANIMATION),
            chunk(*b"ANIM", &[0; 6]),
            chunk(*b"ANMF", &frame),
        ]);
        assert_eq!(
            draw(&animation),
            Err(LogoError::Unreadable),
            "a frame of 16 by 16 pixels has a place of one"
        );
    }

    #[test]
    fn bug_the_unseen_color_of_a_clear_pixel_does_not_tint_a_logo() {
        // PNG, 12.3: "the transparent pixels carry no useful data".
        const INK: [u8; 4] = [230, 40, 30, 255];
        let lines = png(4 * EDGE, 4 * EDGE, |x, _| if x % 4 < 3 { INK } else { [0; 4] });
        let logo = drawn(&draw(&lines).unwrap());
        let is_ink = |pixel: &Rgba<u8>| {
            pixel.0.iter().zip(INK).take(3).all(|(channel, ink)| channel.abs_diff(ink) <= 4)
        };
        let tinted = logo.pixels().find(|pixel| pixel.0[3] >= 128 && !is_ink(pixel));
        assert_eq!(tinted, None, "the only color drawn is {INK:?}");
    }

    #[test]
    fn a_changed_logo_is_drawn_or_refused_but_never_panics() {
        let mark = |x: u32, y: u32| if (x + y) % 9 < 4 { [230, 40, 30, 255] } else { [0; 4] };
        let formats = [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::WebP, ImageFormat::Gif];
        let mut logos = formats.map(|format| encoded(24, 24, format, mark)).to_vec();
        logos.push(include_bytes!("../tests/fixtures/webp_animation.webp").to_vec());
        logos.push(webp(&[lossy_frame(24)]));
        assert_reads_any(2_048, changed_bytes(logos), |bytes| drop(draw(&bytes)));
    }
}
