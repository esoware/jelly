use std::io::Cursor;

use image::{DynamicImage, ImageDecoder as _, ImageFormat, ImageReader, Limits};
use quircs::Quirc;

/// Three 4K screens in one capture, and room for a busy one.
const MAX_PIXELS: u64 = 40_000_000;
const MAX_FILE_BYTES: usize = 32 * 1024 * 1024;
/// Four channels of 16 bits.
const MAX_DECODED_BYTES: u64 = 8 * MAX_PIXELS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QrError {
    TooLarge,
    Unreadable,
    NoCode,
    SeveralCodes,
}

impl QrError {
    pub(crate) const fn copy(self) -> &'static str {
        match self {
            Self::TooLarge => "This image is too large. Crop it to the QR code.",
            Self::Unreadable => "Could not read this image. Use a PNG or JPEG file.",
            Self::NoCode => "Could not find a QR code in this image.",
            Self::SeveralCodes => {
                "This image has more than one QR code. Crop it to the one you want."
            }
        }
    }
}

/// The text of the only code in `file`. With several, only the user knows which one was meant.
pub(crate) fn read(file: &[u8]) -> Result<String, QrError> {
    if file.len() > MAX_FILE_BYTES {
        return Err(QrError::TooLarge);
    }
    let image = decode(file)?;
    let (width, height) = (image.width() as usize, image.height() as usize);
    let pixels = image.into_luma_alpha8().into_raw();
    // A clear pixel is black underneath, and is seen on a light page.
    let mut shades: Vec<u8> = pixels
        .as_chunks()
        .0
        .iter()
        .map(|&[shade, alpha]| {
            let (shade, alpha) = (u16::from(shade), u16::from(alpha));
            let seen = (shade * alpha + 255 * (255 - alpha)) / 255;
            u8::try_from(seen).unwrap_or(u8::MAX)
        })
        .collect();
    drop(pixels);
    // `quircs` stops at 32 finder patterns, so a crafted image can't keep it busy.
    let mut reader = Quirc::default();
    let mut texts = texts_in(&mut reader, (width, height), &shades);
    if texts.is_empty() {
        // A dark page shows its codes light on dark.
        for shade in &mut shades {
            *shade = !*shade;
        }
        texts = texts_in(&mut reader, (width, height), &shades);
    }
    match texts.as_slice() {
        [] => Err(QrError::NoCode),
        [_] => Ok(texts.remove(0)),
        [_, ..] => Err(QrError::SeveralCodes),
    }
}

fn texts_in(reader: &mut Quirc, (width, height): (usize, usize), shades: &[u8]) -> Vec<String> {
    let codes = reader.identify(width, height, shades);
    codes.filter_map(|code| String::from_utf8(code.ok()?.decode().ok()?.payload).ok()).collect()
}

fn decode(file: &[u8]) -> Result<DynamicImage, QrError> {
    let format = image::guess_format(file).map_err(|_| QrError::Unreadable)?;
    // `image-webp` trusts the sizes that a file claims.
    if !matches!(format, ImageFormat::Png | ImageFormat::Jpeg) {
        return Err(QrError::Unreadable);
    }
    let mut reader = ImageReader::with_format(Cursor::new(file), format);
    let mut limits = Limits::no_limits();
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(|_| QrError::Unreadable)?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(QrError::TooLarge);
    }
    DynamicImage::from_decoder(decoder).map_err(|_| QrError::Unreadable)
}

#[cfg(test)]
mod tests {
    use image::{GrayImage, Luma};

    use super::*;

    macro_rules! fixture {
        ($name:literal) => {
            include_bytes!(concat!("../tests/fixtures/qr/", $name)).as_slice()
        };
    }

    /// The fixtures are from python-qrcode, with the address of BIP-173.
    const REQUEST: &str = "bitcoin:bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4?amount=0.01";

    fn png(image: GrayImage) -> Vec<u8> {
        let mut file = Cursor::new(Vec::new());
        DynamicImage::from(image).write_to(&mut file, ImageFormat::Png).unwrap();
        file.into_inner()
    }

    #[test]
    fn the_only_code_of_an_image_is_read_however_it_was_captured() {
        for (name, file) in [
            ("one", fixture!("one.png")),
            ("transparent", fixture!("transparent.png")),
            ("inverted", fixture!("inverted.png")),
            ("photo", fixture!("photo.jpg")),
        ] {
            assert_eq!(read(file).as_deref(), Ok(REQUEST), "{name}");
        }
    }

    #[test]
    fn an_image_without_exactly_one_code_is_refused() {
        assert_eq!(read(fixture!("two.png")), Err(QrError::SeveralCodes));
        assert_eq!(read(&png(GrayImage::from_pixel(40, 40, Luma([255])))), Err(QrError::NoCode));
        for (file, name) in [
            (b"not an image".as_slice(), "text"),
            (b"GIF89a\x01\x00\x01\x00", "a gif"),
            (&fixture!("one.png")[..200], "a cut file"),
            (b"", "nothing"),
        ] {
            assert_eq!(read(file), Err(QrError::Unreadable), "{name}");
        }
    }

    #[test]
    fn an_image_that_claims_a_huge_size_is_refused_before_it_is_decoded() {
        let mut claimed = png(GrayImage::new(1, 1));
        // The width and height of the header chunk, whose checksum follows them.
        claimed[16..24].copy_from_slice(&[0, 0, 0x40, 0, 0, 0, 0x40, 0]);
        let mut checksum = u32::MAX;
        for byte in &claimed[12..29] {
            checksum ^= u32::from(*byte);
            for _ in 0..8 {
                checksum = (checksum >> 1) ^ (0xedb8_8320 & (checksum & 1).wrapping_neg());
            }
        }
        claimed[29..33].copy_from_slice(&(!checksum).to_be_bytes());
        assert_eq!(read(&claimed), Err(QrError::TooLarge));
        assert_eq!(read(&vec![0; MAX_FILE_BYTES + 1]), Err(QrError::TooLarge));
    }
}
