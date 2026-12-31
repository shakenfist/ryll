/// LZ decompression algorithm
///
/// LZ is a simpler compression scheme than GLZ - it only supports
/// back-references within the current image, no cross-frame references.
use anyhow::{anyhow, Result};
use byteorder::{BigEndian, ReadBytesExt};
use std::io::{Cursor, Read};

use crate::{limits, DecompressedImage};

const LZ_MAGIC: &[u8; 4] = b"  ZL";
const LZ_MAX_COPY: u8 = 32;
const LZ_VERSION: u32 = 0x0001_0001;
/// `LZ_IMAGE_TYPE_XXXA`: 32-bit pixels of which only the alpha is sent.
const LZ_IMAGE_TYPE_XXXA: u32 = 10;

/// Decompress LZ image data
///
/// # Arguments
/// * `data` - The compressed LZ data
///
/// # Returns
/// * `DecompressedImage` with RGBA pixels
pub fn decompress_lz(data: &[u8]) -> Result<DecompressedImage> {
    if data.len() < 28 {
        return Err(anyhow!("LZ data too short for header"));
    }

    let mut cursor = Cursor::new(data);

    // Read header (big-endian!)
    let mut magic = [0u8; 4];
    cursor.read_exact(&mut magic)?;

    // Magic is stored reversed
    if magic != *LZ_MAGIC {
        return Err(anyhow!(
            "Invalid LZ magic: {:?} (expected {:?})",
            magic,
            LZ_MAGIC
        ));
    }

    let version_major = cursor.read_u16::<BigEndian>()?;
    let version_minor = cursor.read_u16::<BigEndian>()?;

    if version_major != 1 {
        return Err(anyhow!(
            "Unsupported LZ version: {}.{}",
            version_major,
            version_minor
        ));
    }

    // 3 bytes padding
    let mut _padding = [0u8; 3];
    cursor.read_exact(&mut _padding)?;

    let _img_type = cursor.read_u8()?;
    let width = cursor.read_u32::<BigEndian>()?;
    let height = cursor.read_u32::<BigEndian>()?;
    let _stride = cursor.read_u32::<BigEndian>()?;
    let top_down = cursor.read_u32::<BigEndian>()? != 0;

    // Output buffer (RGBA)
    let Some(output_size) = limits::rgba_len(width as usize, height as usize) else {
        return Err(anyhow!("LZ image dimensions refused: {}x{}", width, height));
    };
    let mut output = vec![0u8; output_size];

    // Compressed data starts after the 28-byte header.
    // This implementation follows the kerbside Python reference
    // decompressor in testclient/ryll/decompressors.py.
    let mut data_offset = 28usize;
    let mut out_idx = 0usize;

    while out_idx < output_size && data_offset < data.len() {
        let ctrl = data[data_offset];
        data_offset += 1;

        if ctrl < LZ_MAX_COPY {
            // Literal pixels: (ctrl + 1) BGR triplets
            for _ in 0..(ctrl as usize + 1) {
                if data_offset + 3 > data.len() || out_idx + 4 > output_size {
                    break;
                }
                output[out_idx] = data[data_offset + 2]; // R
                output[out_idx + 1] = data[data_offset + 1]; // G
                output[out_idx + 2] = data[data_offset]; // B
                output[out_idx + 3] = 255; // A
                data_offset += 3;
                out_idx += 4;
            }
        } else {
            // Back-reference within current image
            let mut length = (ctrl >> 5) as usize;
            let mut pixel_offset = ((ctrl & 0x1F) as usize) << 8;

            // Variable-length run encoding
            if length == 7 {
                loop {
                    if data_offset >= data.len() {
                        break;
                    }
                    let b = data[data_offset];
                    data_offset += 1;
                    length += b as usize;
                    if b != 255 {
                        break;
                    }
                }
            }

            // Read offset low byte
            if data_offset >= data.len() {
                break;
            }
            let code = data[data_offset] as usize;
            data_offset += 1;
            pixel_offset += code;

            // Large offset encoding
            if code == 255 && (pixel_offset - code) == (31 << 8) {
                if data_offset + 2 > data.len() {
                    break;
                }
                pixel_offset =
                    ((data[data_offset] as usize) << 8) | (data[data_offset + 1] as usize);
                pixel_offset += 8191;
                data_offset += 2;
            }

            pixel_offset += 1;

            // Copy pixels from earlier in output. A reference before
            // the start of the image is malformed; refuse it rather
            // than wrap: a wrapped source one pixel before the start
            // overflows the `src + 4` bounds check below.
            let Some(src_start) = out_idx.checked_sub(pixel_offset * 4) else {
                return Err(anyhow!(
                    "LZ back-reference {} pixels before pixel {} is before the image start",
                    pixel_offset,
                    out_idx / 4
                ));
            };

            if pixel_offset == 1 {
                // Repeat the directly previous pixel
                for _ in 0..length {
                    if out_idx + 4 > output_size || src_start >= output.len() {
                        break;
                    }
                    output[out_idx] = output[src_start];
                    output[out_idx + 1] = output[src_start + 1];
                    output[out_idx + 2] = output[src_start + 2];
                    output[out_idx + 3] = output[src_start + 3];
                    out_idx += 4;
                }
            } else {
                // Copy a block of earlier pixels, advancing the source
                let mut src = src_start;
                for _ in 0..length {
                    if out_idx + 4 > output_size || src + 4 > output.len() {
                        break;
                    }
                    output[out_idx] = output[src];
                    output[out_idx + 1] = output[src + 1];
                    output[out_idx + 2] = output[src + 2];
                    output[out_idx + 3] = output[src + 3];
                    out_idx += 4;
                    src += 4;
                }
            }
        }
    }

    if !top_down {
        let row_bytes = width as usize * 4;
        let mut flipped = vec![0u8; output.len()];
        for y in 0..height as usize {
            let src = y * row_bytes;
            let dst = (height as usize - 1 - y) * row_bytes;
            flipped[dst..dst + row_bytes].copy_from_slice(&output[src..src + row_bytes]);
        }
        output = flipped;
    }

    DecompressedImage::new(width, height, output, 0)
        .ok_or_else(|| anyhow!("LZ image dimensions refused: {}x{}", width, height))
}

/// Decompress the alpha plane of a `JPEG_ALPHA` image: an LZ stream of
/// type `XXXA`, whose literals are single alpha bytes.
///
/// `width`, `height` and `top_down` are what the image that holds the
/// stream says, and the stream's own header must agree. Returns one byte
/// per pixel, with the rows top-down whichever way they were sent.
///
/// Unlike [`decompress_lz`], this refuses a stream that does not fill the
/// image exactly, as the missing alpha would show as transparent pixels.
///
/// # Errors
///
/// If the header is not that of such a stream, the dimensions are refused
/// by [`limits::rgba_len`], or the data is malformed or too short.
pub fn decompress_lz_alpha(
    data: &[u8],
    width: u32,
    height: u32,
    top_down: bool,
) -> Result<Vec<u8>> {
    let mut input = Cursor::new(data);
    let mut magic = [0u8; 4];
    input.read_exact(&mut magic)?;
    let mut header = [0u32; 6];
    input.read_u32_into::<BigEndian>(&mut header)?;
    let [version, img_type, lz_width, lz_height, stride, lz_top_down] = header;

    if magic != *LZ_MAGIC || version != LZ_VERSION || img_type != LZ_IMAGE_TYPE_XXXA {
        return Err(anyhow!(
            "not an LZ alpha stream: magic {magic:?}, version {version:#x}, type {img_type}"
        ));
    }
    if (lz_width, lz_height, lz_top_down != 0) != (width, height, top_down) {
        return Err(anyhow!(
            "LZ alpha is {lz_width}x{lz_height} (top-down {lz_top_down}), \
             its image {width}x{height} (top-down {top_down})"
        ));
    }
    let Some(rgba_size) = limits::rgba_len(width as usize, height as usize) else {
        return Err(anyhow!("LZ alpha dimensions refused: {width}x{height}"));
    };
    // The stride is that of the 32-bit pixels the alpha was taken from.
    // The limits above keep the product well inside a u32.
    if stride != width * 4 {
        return Err(anyhow!("LZ alpha stride {stride} for width {width}"));
    }

    let size = rgba_size / 4;
    let mut alpha = Vec::with_capacity(size);
    while alpha.len() < size {
        let ctrl = input.read_u8()?;
        let room = size - alpha.len();

        if ctrl < LZ_MAX_COPY {
            let count = ctrl as usize + 1;
            let start = input.position() as usize;
            let literals = data
                .get(start..start + count)
                .ok_or_else(|| anyhow!("LZ alpha data ends within a run of literals"))?;
            if count > room {
                return Err(anyhow!("LZ alpha literals run past the image"));
            }
            alpha.extend_from_slice(literals);
            input.set_position((start + count) as u64);
            continue;
        }

        // Matches of one or two pixels are not worth sending when a pixel
        // is a byte, so the length is biased by two more than for RGB32.
        let mut length = (ctrl >> 5) as usize + 2;
        if ctrl >> 5 == 7 {
            loop {
                let more = input.read_u8()?;
                length += more as usize;
                if more != 255 || length > room {
                    break;
                }
            }
        }
        if length > room {
            return Err(anyhow!("LZ alpha back-reference runs past the image"));
        }
        let high = ((ctrl & 0x1F) as usize) << 8;
        let low = input.read_u8()? as usize;
        let distance = if high == 31 << 8 && low == 255 {
            input.read_u16::<BigEndian>()? as usize + 8191 + 1
        } else {
            high + low + 1
        };

        let Some(start) = alpha.len().checked_sub(distance) else {
            return Err(anyhow!(
                "LZ alpha back-reference {distance} pixels before pixel {} is before the image start",
                alpha.len()
            ));
        };
        // A match may overlap the pixels it produces, so copy one by one.
        for i in start..start + length {
            alpha.push(alpha[i]);
        }
    }

    if !top_down {
        let width = width as usize;
        let rows = height as usize;
        for y in 0..rows / 2 {
            let (above, below) = alpha.split_at_mut((rows - 1 - y) * width);
            above[y * width..][..width].swap_with_slice(&mut below[..width]);
        }
    }
    Ok(alpha)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lz_absurd_dimensions_refused_before_allocation() {
        // 65535 x 65535 is 17 GiB of RGBA; a tiny payload must be refused
        // rather than allocating it.
        let mut data = Vec::new();
        data.extend_from_slice(LZ_MAGIC);
        data.extend_from_slice(&[0, 1]); // Version major
        data.extend_from_slice(&[0, 0]); // Version minor
        data.extend_from_slice(&[0, 0, 0]); // Padding
        data.push(0); // Type
        data.extend_from_slice(&65535u32.to_be_bytes()); // Width
        data.extend_from_slice(&65535u32.to_be_bytes()); // Height
        data.extend_from_slice(&0u32.to_be_bytes()); // Stride
        data.extend_from_slice(&1u32.to_be_bytes()); // Top down
        data.extend_from_slice(&[0, 1, 2, 3]); // Tiny payload

        let err = decompress_lz(&data).expect_err("absurd dimensions must be refused");
        assert!(err.to_string().contains("65535x65535"), "{}", err);
    }

    /// A 2x1 top-down LZ image: one literal pixel, then `refs`.
    fn lz_image_2x1(refs: &[u8]) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(LZ_MAGIC);
        data.extend_from_slice(&[0, 1]); // Version major
        data.extend_from_slice(&[0, 0]); // Version minor
        data.extend_from_slice(&[0, 0, 0]); // Padding
        data.push(0); // Type
        data.extend_from_slice(&2u32.to_be_bytes()); // Width
        data.extend_from_slice(&1u32.to_be_bytes()); // Height
        data.extend_from_slice(&8u32.to_be_bytes()); // Stride
        data.extend_from_slice(&1u32.to_be_bytes()); // Top down
        data.extend_from_slice(&[0x00, 10, 20, 30]); // One literal BGR pixel
        data.extend_from_slice(refs);
        data
    }

    #[test]
    fn lz_back_reference_before_image_start_is_refused() {
        // ctrl 0x20: a one-pixel back-reference; offset byte 1 makes
        // the distance 2 pixels from pixel 1, one before the start.
        // This used to panic on an overflowing bounds check.
        let err = decompress_lz(&lz_image_2x1(&[0x20, 0x01]))
            .expect_err("a reference before the image start must be refused");
        assert!(
            err.to_string().contains("before the image start"),
            "{}",
            err
        );
    }

    #[test]
    fn lz_back_reference_to_previous_pixel_still_decodes() {
        // The same image with offset byte 0: a distance of one pixel,
        // which repeats the literal. The refusal above must not catch
        // this legitimate reference.
        let img = decompress_lz(&lz_image_2x1(&[0x20, 0x00])).expect("valid reference");
        assert_eq!(img.pixels, vec![30, 20, 10, 255, 30, 20, 10, 255]);
    }

    /// LZ reports no image id, for the same reason LZ4 does not: the
    /// field is GLZ's, and a consumer takes a non-GLZ image's id from
    /// elsewhere (#697).
    #[test]
    fn lz_reports_no_glz_metadata() {
        let img = decompress_lz(&lz_image_2x1(&[0x20, 0x00])).expect("a valid image decodes");
        assert_eq!(img.image_id, 0);
        assert_eq!(img.win_head_dist, 0);
    }

    #[test]
    fn test_lz_header_parse() {
        // Minimal LZ header (28 bytes)
        let mut header = Vec::new();
        header.extend_from_slice(b"  ZL"); // Magic
        header.extend_from_slice(&[0, 1]); // Version major
        header.extend_from_slice(&[0, 0]); // Version minor
        header.extend_from_slice(&[0, 0, 0]); // Padding
        header.push(0); // Type
        header.extend_from_slice(&[0, 0, 0, 2]); // Width = 2
        header.extend_from_slice(&[0, 0, 0, 2]); // Height = 2
        header.extend_from_slice(&[0, 0, 0, 8]); // Stride = 8
        header.extend_from_slice(&[0, 0, 0, 1]); // Top down = 1

        // Add some literal pixels (ctrl=3 means 4 pixels)
        header.push(3);
        // 4 BGR triplets
        for _ in 0..4 {
            header.extend_from_slice(&[0, 128, 255]); // BGR
        }

        let result = decompress_lz(&header);
        assert!(result.is_ok());

        let img = result.unwrap();
        assert_eq!(img.width, 2);
        assert_eq!(img.height, 2);
        assert_eq!(img.pixels.len(), 16); // 2x2x4 RGBA
    }

    /// An LZ alpha stream: the header for `width` x `height`, then `body`.
    fn lz_alpha(width: u32, height: u32, top_down: bool, body: &[u8]) -> Vec<u8> {
        let mut data = LZ_MAGIC.to_vec();
        for value in [
            LZ_VERSION,
            LZ_IMAGE_TYPE_XXXA,
            width,
            height,
            width.wrapping_mul(4),
            u32::from(top_down),
        ] {
            data.extend_from_slice(&value.to_be_bytes());
        }
        data.extend_from_slice(body);
        data
    }

    fn alpha_error(data: &[u8], width: u32, height: u32) -> String {
        decompress_lz_alpha(data, width, height, true)
            .expect_err("must be refused")
            .to_string()
    }

    #[test]
    fn lz_alpha_decodes_a_stream_written_out_byte_for_byte() {
        // Not built from this module's constants, so that it holds them
        // to spice-common's lz_common.h.
        let data = [
            0x20, 0x20, 0x5A, 0x4C, // magic
            0, 1, 0, 1, // version 1.1
            0, 0, 0, 10, // LZ_IMAGE_TYPE_XXXA
            0, 0, 0, 3, // width
            0, 0, 0, 2, // height
            0, 0, 0, 12, // stride
            0, 0, 0, 1, // top-down
            1, 0x80, 0xFF, // two literals
            0x40, 0, // a run of four
        ];
        assert_eq!(
            decompress_lz_alpha(&data, 3, 2, true).unwrap(),
            [0x80, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]
        );
    }

    #[test]
    fn lz_alpha_literals_come_back_top_down_whichever_way_they_were_sent() {
        let body = [5, 1, 2, 3, 4, 5, 6];
        assert_eq!(
            decompress_lz_alpha(&lz_alpha(2, 3, true, &body), 2, 3, true).unwrap(),
            [1, 2, 3, 4, 5, 6]
        );
        assert_eq!(
            decompress_lz_alpha(&lz_alpha(2, 3, false, &body), 2, 3, false).unwrap(),
            [5, 6, 3, 4, 1, 2]
        );
    }

    #[test]
    fn lz_alpha_matches_are_two_longer_than_for_rgb() {
        let decode = |width, body: &[u8]| {
            decompress_lz_alpha(&lz_alpha(width, 1, true, body), width, 1, true).unwrap()
        };
        // Control 0x20 is the shortest match: three pixels, here a run.
        assert_eq!(decode(4, &[0, 7, 0x20, 0]), [7; 4]);
        // Distance two overlaps the pixels the match itself makes.
        assert_eq!(decode(7, &[1, 7, 8, 0x60, 1]), [7, 8, 7, 8, 7, 8, 7]);
        // Length code 7 is extended by bytes up to the first that is not
        // 255: 7 + 255 + 3 + 2 pixels.
        assert_eq!(decode(268, &[0, 9, 0xE0, 255, 3, 0]), [9; 268]);
    }

    #[test]
    fn lz_alpha_far_matches_reach_past_the_short_distance() {
        // One pixel of 1, then a run of 2 so that the image so far is
        // `distance` long, then a match of three from its start.
        let decode = |distance: usize, reference: &[u8]| {
            let mut body = vec![1, 1, 2, 0xE0];
            let mut extension = distance - 2 - 7 - 2;
            while extension >= 255 {
                body.push(255);
                extension -= 255;
            }
            body.extend_from_slice(&[extension as u8, 0]);
            body.extend_from_slice(reference);
            let width = distance as u32 + 3;
            let alpha =
                decompress_lz_alpha(&lz_alpha(width, 1, true, &body), width, 1, true).unwrap();
            alpha[distance..].to_vec()
        };
        // The furthest the 13-bit distance reaches, then the first of the
        // 16-bit ones, which start where it stops.
        assert_eq!(decode(8191, &[0x3F, 254]), [1, 2, 2]);
        assert_eq!(decode(8192, &[0x3F, 255, 0, 0]), [1, 2, 2]);
        assert_eq!(decode(8193, &[0x3F, 255, 0, 1]), [1, 2, 2]);
    }

    #[test]
    fn lz_alpha_header_that_does_not_fit_the_image_is_refused() {
        let good = lz_alpha(2, 1, true, &[1, 3, 4]);
        assert_eq!(decompress_lz_alpha(&good, 2, 1, true).unwrap(), [3, 4]);

        // Each field in turn: magic, version, type, width, height, stride.
        for field in 0..6 {
            let mut bad = good.clone();
            bad[field * 4 + 3] ^= 0x10;
            assert!(
                decompress_lz_alpha(&bad, 2, 1, true).is_err(),
                "field {field}"
            );
        }
        assert!(decompress_lz_alpha(&good, 2, 1, false).is_err());
        assert!(decompress_lz_alpha(&good[..27], 2, 1, true).is_err());

        for (width, height) in [(0, 1), (1, 0), (65535, 65535), (u32::MAX, 1)] {
            let error = alpha_error(&lz_alpha(width, height, true, &[]), width, height);
            assert!(error.contains("refused"), "{error}");
        }
    }

    #[test]
    fn lz_alpha_that_does_not_fill_the_image_exactly_is_refused() {
        let refuse = |body: &[u8]| alpha_error(&lz_alpha(4, 1, true, body), 4, 1);
        assert!(refuse(&[4, 1, 2, 3, 4, 5]).contains("past the image"));
        assert!(refuse(&[0, 7, 0x40, 0]).contains("past the image"));
        assert!(refuse(&[0, 7, 0xE0, 255, 255, 0, 0]).contains("past the image"));
        assert!(refuse(&[0, 7, 0x20, 1]).contains("before the image start"));
        assert!(refuse(&[3, 1, 2]).contains("ends within"));
        // Cut before a control byte, an extension, a distance and a far
        // distance.
        for body in [
            &[0, 7][..],
            &[0, 7, 0xE0],
            &[0, 7, 0x20],
            &[0, 7, 0x3F, 255, 0],
        ] {
            refuse(body);
        }
    }

    proptest::proptest! {
        /// Whatever follows a good header, the decoder returns one byte
        /// for each pixel or an error.
        #[test]
        fn lz_alpha_is_complete_or_refused(
            width in 1u32..40,
            height in 1u32..40,
            top_down: bool,
            body in proptest::collection::vec(proptest::num::u8::ANY, 0..200),
        ) {
            let data = lz_alpha(width, height, top_down, &body);
            if let Ok(alpha) = decompress_lz_alpha(&data, width, height, top_down) {
                proptest::prop_assert_eq!(alpha.len(), (width * height) as usize);
            }
        }
    }
}
