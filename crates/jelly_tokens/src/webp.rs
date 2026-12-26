//! `image-webp` allocates the sizes a file claims before it checks them, and the `image` crate
//! passes it no limit. So it only ever gets a file written here, whose sizes were checked.
//!
//! <https://www.rfc-editor.org/rfc/rfc9649#section-2>

use std::iter;

use image::metadata::Orientation;

use crate::logo::{MAX_DECODED_BYTES, MAX_SOURCE_EDGE};

const FILE_HEADER_BYTES: usize = 12;
const FRAME_HEADER_BYTES: usize = 16;
const HAS_ANIMATION: u8 = 1 << 1;
const HAS_ALPHA: u8 = 1 << 4;

/// How `image-webp` 0.2.4 starts every lossless image, stored logos included: one group of prefix
/// codes and no color cache.
const OWN_START: [u8; 5] = [0xcd, 0x55, 0x20, 0x22, 0x02];

/// `image-webp` 0.2.4 builds a table for every prefix code a lossless stream declares, used or not.
/// The most is 69,952 bytes for a group of 82 bits, whose green code has 2,048 lengths of 11.
const MAX_TABLE_BYTES_PER_STREAM_BYTE: u64 = 7_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Size {
    pub(crate) width: u32,
    pub(crate) height: u32,
}

#[derive(Debug)]
pub(crate) struct Frame {
    pub(crate) file: Vec<u8>,
    pub(crate) orientation: Orientation,
    pub(crate) canvas: Size,
    pub(crate) left: u32,
    pub(crate) top: u32,
}

pub(crate) fn first_frame(bytes: &[u8]) -> Option<Frame> {
    let body = bytes.get(FILE_HEADER_BYTES..)?;
    let orientation = find(body, *b"EXIF")
        .and_then(Orientation::from_exif_chunk)
        .unwrap_or(Orientation::NoTransforms);
    let Some(header) = find(body, *b"VP8X") else {
        let (file, canvas) = still(body)?;
        return Some(Frame { file, orientation, canvas, left: 0, top: 0 });
    };

    let canvas = size_at(header, 4)?;
    let (frame, place, left, top) = if header[0] & HAS_ANIMATION == 0 {
        (body, canvas, 0, 0)
    } else {
        let frame = find(body, *b"ANMF")?;
        let left = 2 * number_at(frame, 0)?;
        let top = 2 * number_at(frame, 3)?;
        (frame.get(FRAME_HEADER_BYTES..)?, size_at(frame, 6)?, left, top)
    };
    let (file, size) = still(frame)?;
    let is_sound = size == place && is_drawable(canvas);
    is_sound.then_some(Frame { file, orientation, canvas, left, top })
}

fn still(body: &[u8]) -> Option<(Vec<u8>, Size)> {
    let mut alpha = None;
    for (name, image) in chunks(body) {
        match &name {
            b"ALPH" => alpha = Some(image),
            b"VP8L" => {
                let size = lossless_size(image)?;
                let is_safe = is_drawable(size) && image[5..].starts_with(&OWN_START);
                return is_safe.then(|| (file(&[(name, image)]), size));
            }
            b"VP8 " => {
                let size = lossy_size(image)?;
                let is_safe =
                    is_drawable(size) && alpha.is_none_or(|alpha| has_small_tables(alpha, size));
                return is_safe.then(|| match alpha {
                    None => (file(&[(name, image)]), size),
                    Some(alpha) => {
                        let header = alpha_header(size);
                        let chunks = [(*b"VP8X", &header[..]), (*b"ALPH", alpha), (name, image)];
                        (file(&chunks), size)
                    }
                });
            }
            _ => {}
        }
    }
    None
}

fn lossless_size(image: &[u8]) -> Option<Size> {
    let [0x2f, a, b, c, d] = *image.first_chunk()? else { return None };
    let sizes = u32::from_le_bytes([a, b, c, d]);
    Some(Size { width: 1 + (sizes & 0x3fff), height: 1 + ((sizes >> 14) & 0x3fff) })
}

fn lossy_size(image: &[u8]) -> Option<Size> {
    let [_, _, _, 0x9d, 0x01, 0x2a, a, b, c, d] = *image.first_chunk()? else { return None };
    let edge = |low, high| u32::from(u16::from_le_bytes([low, high]) & 0x3fff);
    Some(Size { width: edge(a, b), height: edge(c, d) })
}

fn is_drawable(Size { width, height }: Size) -> bool {
    [width, height].iter().all(|edge| (1..=MAX_SOURCE_EDGE).contains(edge))
}

fn has_small_tables(alpha: &[u8], Size { width, height }: Size) -> bool {
    let is_compressed = alpha.first().is_some_and(|info| info & 0b11 == 1);
    let pixel_bytes = 4 * u64::from(width) * u64::from(height);
    let stream_bytes = u64::try_from(alpha.len()).expect("a logo is a few megabytes at most");
    let table_bytes = MAX_TABLE_BYTES_PER_STREAM_BYTE * stream_bytes;
    !is_compressed || pixel_bytes + table_bytes <= MAX_DECODED_BYTES
}

const fn alpha_header(Size { width, height }: Size) -> [u8; 10] {
    let wide = (width - 1).to_le_bytes();
    let high = (height - 1).to_le_bytes();
    [HAS_ALPHA, 0, 0, 0, wide[0], wide[1], wide[2], high[0], high[1], high[2]]
}

fn number_at(header: &[u8], at: usize) -> Option<u32> {
    let [a, b, c] = *header.get(at..)?.first_chunk()?;
    Some(u32::from_le_bytes([a, b, c, 0]))
}

fn size_at(header: &[u8], at: usize) -> Option<Size> {
    Some(Size { width: 1 + number_at(header, at)?, height: 1 + number_at(header, at + 3)? })
}

/// A chunk that claims more than is left ends with the file.
fn chunks(body: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut rest = body;
    iter::from_fn(move || {
        let (&name, after_name) = rest.split_first_chunk()?;
        let (&size, after_size) = after_name.split_first_chunk()?;
        let size = usize::try_from(u32::from_le_bytes(size)).ok()?;
        let (data, after_data) = after_size.split_at(size.min(after_size.len()));
        rest = after_data.get(size % 2..).unwrap_or_default();
        Some((name, data))
    })
}

fn find(body: &[u8], wanted: [u8; 4]) -> Option<&[u8]> {
    chunks(body).find(|&(name, _)| name == wanted).map(|(_, data)| data)
}

fn file(chunks: &[([u8; 4], &[u8])]) -> Vec<u8> {
    let mut body = b"WEBP".to_vec();
    for &(name, data) in chunks {
        push_chunk(&mut body, name, data);
    }
    let mut file = Vec::with_capacity(body.len() + 8);
    push_chunk(&mut file, *b"RIFF", &body);
    file
}

fn push_chunk(bytes: &mut Vec<u8>, name: [u8; 4], data: &[u8]) {
    let size = u32::try_from(data.len()).expect("a logo is a few megabytes at most");
    bytes.extend(name);
    bytes.extend(size.to_le_bytes());
    bytes.extend(data);
    if !data.len().is_multiple_of(2) {
        bytes.push(0);
    }
}
