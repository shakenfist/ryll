//! Decodes the display channel's JPEG_ALPHA images.
//!
//! spice-server may send one in place of an RGBA bitmap that it would
//! otherwise compress with QUIC, mostly photo-like content, when JPEG is
//! enabled, as it is by default over a link found to be slow. The Windows
//! QXL display driver sends its bitmaps as RGBA.

use shakenfist_spice_compression::{decompress_lz_alpha, DecompressedImage, JpegDecoder};
use shakenfist_spice_protocol::constants::jpeg_alpha_flags;
use shakenfist_spice_protocol::messages::{ImageDescriptor, JpegAlphaHeader};
use shakenfist_spice_protocol::reader::BoundedReader;
use shakenfist_spice_protocol::warn_once;

/// Decode a JPEG_ALPHA image: the colour from its JPEG, whose rows are
/// always top-down, and the alpha from the LZ stream behind it, whose rows
/// are in the order the image's flags say.
pub(super) fn decode_jpeg_alpha(
    jpeg_decoder: &dyn JpegDecoder,
    img_desc: &ImageDescriptor,
    image_data: &[u8],
) -> Option<DecompressedImage> {
    let (width, height) = (img_desc.width, img_desc.height);
    let (header, jpeg, alpha) =
        match JpegAlphaHeader::read_data(&mut BoundedReader::new(image_data)) {
            Ok(parts) => parts,
            Err(e) => {
                warn_once!(
                    "display:decode_failure:jpeg_alpha:bad_sizes",
                    "display: JPEG_ALPHA sizes do not fit its data: {}",
                    e
                );
                return None;
            }
        };

    // The alpha first: it is checked against the descriptor's size before
    // anything is allocated, and the JPEG is the dearer of the two.
    let top_down = header.flags & jpeg_alpha_flags::TOP_DOWN != 0;
    let alpha = match decompress_lz_alpha(alpha, width, height, top_down) {
        Ok(alpha) => alpha,
        Err(e) => {
            warn_once!(
                "display:decode_failure:jpeg_alpha:alpha_failed",
                "display: JPEG_ALPHA alpha decompression failed: {}",
                e
            );
            return None;
        }
    };

    let Some(mut decoded) = jpeg_decoder.decode(jpeg) else {
        warn_once!(
            "display:decode_failure:jpeg_alpha:jpeg_failed",
            "display: JPEG_ALPHA JPEG decode failed (backend {})",
            jpeg_decoder.name()
        );
        return None;
    };
    if (decoded.width, decoded.height) != (width, height) {
        warn_once!(
            "display:decode_failure:jpeg_alpha:size_mismatch",
            "display: JPEG_ALPHA JPEG is {}x{}, its image {}x{}",
            decoded.width,
            decoded.height,
            width,
            height
        );
        return None;
    }

    for (px, alpha) in decoded.rgba.as_chunks_mut::<4>().0.iter_mut().zip(alpha) {
        px[3] = alpha;
    }
    let image = DecompressedImage::new(width, height, decoded.rgba, img_desc.image_id);
    // A backstop: the alpha decoder has applied `rgba_len`, and the JPEG
    // is the same size.
    if image.is_none() {
        warn_once!(
            "display:decode_failure:jpeg_alpha:dimensions_refused",
            "display: JPEG_ALPHA dimensions refused: {}x{}",
            width,
            height
        );
    }
    image
}
