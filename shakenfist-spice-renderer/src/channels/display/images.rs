//! Decoding a source image and emitting its pixels.

use std::io::Read;
use std::time::Instant;

use anyhow::Result;
use flate2::read::ZlibDecoder;
use tracing::debug;

use super::{event_clip, ltrb, DisplayChannel};
use crate::channels::jpeg_alpha::decode_jpeg_alpha;
use crate::channels::ChannelEvent;
use crate::snapshots::DecodeResult;
use shakenfist_spice_compression::{
    decompress_glz_and_insert, decompress_lz, decompress_spice_lz4, limits, quic_decode,
    DecompressedImage,
};
use shakenfist_spice_protocol::constants::{bitmap_flags, bitmap_fmt};
use shakenfist_spice_protocol::messages::{
    BinaryData, BitmapHeader, DrawBase, ImageDescriptor, Rect, WireType,
};
use shakenfist_spice_protocol::parse::read_u32_le;
use shakenfist_spice_protocol::reader::BoundedReader;
use shakenfist_spice_protocol::{
    warn_once, ImageType, IMAGE_FLAGS_CACHE_ME, IMAGE_FLAGS_CACHE_REPLACE_ME,
};

/// Why a ZLIB_GLZ_RGB payload was refused before GLZ decoding.
#[derive(Debug)]
pub(super) enum InflateGlzError {
    /// `rgba_len` refused the descriptor's dimensions.
    DimensionsRefused,
    /// The declared GLZ size exceeds the limit for the dimensions.
    DeclaredTooLarge,
    /// The zlib stream inflated past the declared GLZ size.
    ExceedsDeclared,
    /// The stream ended short of the declared GLZ size.
    SizeMismatch { inflated: usize },
    /// The zlib stream was malformed.
    Zlib(std::io::Error),
}

/// Fixed allowance for the GLZ header, which is 33 bytes, plus slack.
const GLZ_STREAM_FIXED_OVERHEAD: usize = 64;

/// Upper bound on the inflated GLZ stream for a `width` x `height` image.
///
/// A GLZ stream can be slightly larger than the RGBA it decodes to:
/// incompressible RGBA costs about 4 + 2/32 bytes a pixel plus a 33
/// byte header (spice/server/glz-encode.tmpl.c). A quarter of the RGBA
/// size plus a fixed allowance covers that.
///
/// `None` when `rgba_len` refuses the dimensions.
pub(super) fn glz_stream_limit(width: usize, height: usize) -> Option<usize> {
    let rgba = limits::rgba_len(width, height)?;
    Some(rgba + rgba / 4 + GLZ_STREAM_FIXED_OVERHEAD)
}

/// Inflate the zlib layer of a ZLIB_GLZ_RGB payload, refusing a
/// decompression bomb.
///
/// `declared_glz_size` is the wire's `glz_data_size`: the exact length
/// of the GLZ stream after inflating (see `glz_size` in the server's
/// image-encoders.cpp, and canvas_base.c in spice-common, which
/// allocates exactly that many bytes for the inflate). It counts
/// compressed GLZ bytes, not RGBA bytes. It must fit within the limit
/// and match the inflated length, and the inflate stops one byte past
/// it.
pub(super) fn inflate_glz_stream(
    zlib_data: &[u8],
    declared_glz_size: usize,
    width: usize,
    height: usize,
) -> Result<Vec<u8>, InflateGlzError> {
    let limit = glz_stream_limit(width, height).ok_or(InflateGlzError::DimensionsRefused)?;
    if declared_glz_size > limit {
        return Err(InflateGlzError::DeclaredTooLarge);
    }

    let mut decoder = ZlibDecoder::new(zlib_data);
    let mut glz_data = Vec::new();
    // The declared size is exact and already within the limit, so one
    // byte past it tells "exactly the size" from "over it" without
    // inflating any further.
    decoder
        .by_ref()
        .take(declared_glz_size as u64 + 1)
        .read_to_end(&mut glz_data)
        .map_err(InflateGlzError::Zlib)?;
    if glz_data.len() > declared_glz_size {
        return Err(InflateGlzError::ExceedsDeclared);
    }
    if glz_data.len() != declared_glz_size {
        return Err(InflateGlzError::SizeMismatch {
            inflated: glz_data.len(),
        });
    }
    Ok(glz_data)
}

/// The id spice-server gives the primary surface, the guest's screen.
const PRIMARY_SURFACE_ID: u32 = 0;

/// How `decode_image_and_emit` should composite the decoded
/// source pixels into the destination surface.
#[derive(Debug, Clone, Copy)]
pub(super) enum CompositeMode {
    /// Straight overwrite — emits ChannelEvent::ImageReady.
    /// Used by DRAW_COPY, DRAW_BLEND, DRAW_OPAQUE.
    Overwrite,
    /// Chroma-key — emits ChannelEvent::ImageReadyChroma.
    /// Used by DRAW_TRANSPARENT.
    ChromaKey { chroma_rgba: [u8; 4] },
    /// Constant-alpha source-over — emits ChannelEvent::ImageReadyAlpha.
    /// Used by DRAW_ALPHA_BLEND.
    AlphaBlend { alpha: u8 },
}

#[allow(clippy::too_many_arguments)]
fn build_image_event(
    composite: CompositeMode,
    display_channel_id: u8,
    surface_id: u32,
    left: u32,
    top: u32,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    image_id: u64,
    produced_at_secs: f64,
) -> ChannelEvent {
    match composite {
        CompositeMode::Overwrite => ChannelEvent::ImageReady {
            display_channel_id,
            surface_id,
            left,
            top,
            width,
            height,
            pixels,
            image_id,
            produced_at_secs,
        },
        CompositeMode::ChromaKey { chroma_rgba } => ChannelEvent::ImageReadyChroma {
            display_channel_id,
            surface_id,
            left,
            top,
            width,
            height,
            pixels,
            chroma_rgba,
            image_id,
            produced_at_secs,
        },
        CompositeMode::AlphaBlend { alpha } => ChannelEvent::ImageReadyAlpha {
            display_channel_id,
            surface_id,
            left,
            top,
            width,
            height,
            pixels,
            alpha,
            image_id,
            produced_at_secs,
        },
    }
}

impl DisplayChannel {
    /// Decode `image_data`, the bytes after `img_desc`, and draw
    /// `src_area` of it into `base`'s box.
    ///
    /// `image_data` may be empty. A FromCache image is only its
    /// descriptor, and spice-server marshals the source image after the
    /// draw's fixed fields and before any mask, so a cache hit on a draw
    /// without a mask ends the payload. Each arm below checks the length
    /// of the data it reads.
    #[expect(
        clippy::too_many_lines,
        reason = "one image from descriptor to painted pixels: a match over the \
         image types, then the crop, the cache insert and the emit. Every \
         arm feeds the same decompressed buffer, timing bracket and \
         decode-history record, so splitting the dispatch from the tail \
         would mean passing that half-built state out and back"
    )]
    pub(super) async fn decode_image_and_emit(
        &mut self,
        op_name: &str,
        base: &DrawBase,
        img_desc: &ImageDescriptor,
        image_data: &[u8],
        src_area: &Rect,
        composite: CompositeMode,
    ) -> Result<()> {
        let image_type = ImageType::from_u8(img_desc.image_type);
        let (src_left, src_top, src_right, src_bottom) = ltrb(src_area);

        debug!(
            "display: {}: surface={}, pos=({},{}), size={}x{}, type={:?}, id={}, \
             flags={}, data_bytes={}",
            op_name,
            base.surface_id,
            base.bbox.left as u32,
            base.bbox.top as u32,
            img_desc.width,
            img_desc.height,
            image_type,
            img_desc.image_id,
            img_desc.flags,
            image_data.len()
        );

        // Decode/decompress based on type. The bracket here measures
        // only the decompression dispatch, not header parsing or the
        // downstream emit; that scope matches the diagnostic question
        // "how long does decode itself take per image".
        let decode_start = Instant::now();
        let decompressed: Option<DecompressedImage> = match image_type {
            Some(ImageType::Pixmap) => {
                // BitmapData: a BitmapHeader (18 bytes, or 22 when the
                // palette comes from the cache), then raw pixel rows. The
                // rows are checked below rather than by the protocol
                // crate's BitmapPayload, so that each way they can be
                // wrong keeps its own warning.
                let mut bitmap = BoundedReader::new(image_data);
                if let Ok(header) = BitmapHeader::read(&mut bitmap) {
                    let bmp_fmt = header.format;
                    let bmp_flags = header.flags;
                    let bmp_width = header.x;
                    let bmp_height = header.y;
                    let bmp_stride = header.stride;
                    let top_down = (bmp_flags & bitmap_flags::TOP_DOWN) != 0;
                    // The palette is ignored: 32-bit formats have none.
                    let pixel_data = bitmap.read_bytes(bitmap.remaining())?;

                    debug!(
                        "display: pixmap fmt={}, flags={:#x}, {}x{}, stride={}, top_down={}",
                        bmp_fmt, bmp_flags, bmp_width, bmp_height, bmp_stride, top_down
                    );

                    // Only 32-bit BGRX (fmt=8) and RGBA (fmt=9) are supported
                    if bmp_fmt != bitmap_fmt::BIT32 && bmp_fmt != bitmap_fmt::RGBA {
                        warn_once!(
                            "display:decode_failure:pixmap:format_unsupported",
                            "display: pixmap format {} not supported (only 32-bit)",
                            bmp_fmt
                        );
                        return Ok(());
                    }

                    let width = bmp_width;
                    let height = bmp_height;
                    let stride = bmp_stride as usize;
                    let width_usize = width as usize;
                    let height_usize = height as usize;

                    // A server can send u32::MAX on any of these. `rgba_len`
                    // bounds the allocation below; stride * height is checked
                    // separately so it cannot wrap past the short-data check.
                    let Some(expected_pixels) = limits::rgba_len(width_usize, height_usize) else {
                        warn_once!(
                            "display:decode_failure:pixmap:too_large",
                            "display: pixmap {}x{} outside the {} pixel / {} per-side limits, skipping",
                            width,
                            height,
                            limits::MAX_IMAGE_PIXELS,
                            limits::MAX_IMAGE_DIMENSION
                        );
                        return Ok(());
                    };
                    let Some(needed_bytes) = stride.checked_mul(height_usize) else {
                        warn_once!(
                            "display:decode_failure:pixmap:dimension_overflow",
                            "display: pixmap stride × height overflow (stride={}, height={}), skipping",
                            stride,
                            height
                        );
                        return Ok(());
                    };

                    // Each row copies width * 4 bytes, so a row must fit
                    // its stride or the copy slices past the pixel data
                    // even when stride * height fits it (a 4-byte stride
                    // with a 16384-pixel width).
                    let row_fits_stride = width_usize
                        .checked_mul(4)
                        .is_some_and(|row_bytes| row_bytes <= stride);

                    if needed_bytes > pixel_data.len() {
                        warn_once!(
                            "display:decode_failure:pixmap:short_pixel_data",
                            "display: pixmap data too short (have {}, need {})",
                            pixel_data.len(),
                            needed_bytes
                        );
                        None
                    } else if !row_fits_stride {
                        warn_once!(
                            "display:decode_failure:pixmap:stride_too_small",
                            "display: pixmap stride {} too small for width {}, skipping",
                            stride,
                            width
                        );
                        None
                    } else {
                        let mut rgba = vec![0u8; expected_pixels];
                        let row_bytes = (width as usize) * 4;
                        for y in 0..height as usize {
                            // Rows may be bottom-up unless TOP_DOWN flag is set
                            let src_y = if top_down {
                                y
                            } else {
                                (height as usize) - 1 - y
                            };
                            let src_row = &pixel_data[src_y * stride..src_y * stride + row_bytes];
                            let dst_start = y * row_bytes;
                            for x in 0..width as usize {
                                let si = x * 4;
                                let di = dst_start + x * 4;
                                // BGRX/BGRA -> RGBA
                                rgba[di] = src_row[si + 2]; // R
                                rgba[di + 1] = src_row[si + 1]; // G
                                rgba[di + 2] = src_row[si]; // B
                                rgba[di + 3] = if bmp_fmt == bitmap_fmt::RGBA {
                                    src_row[si + 3]
                                } else {
                                    255
                                };
                            }
                        }
                        let image = DecompressedImage::new(width, height, rgba, img_desc.image_id);
                        if image.is_none() {
                            warn_once!(
                                "display:decode_failure:pixmap:dimensions_refused",
                                "display: pixmap dimensions {}x{} refused, skipping",
                                width,
                                height
                            );
                        }
                        image
                    }
                } else {
                    warn_once!(
                        "display:decode_failure:pixmap:short_bitmap_data",
                        "display: pixmap BitmapData header too short"
                    );
                    None
                }
            }
            Some(ImageType::GlzRgb) => {
                // Skip 4-byte data_size prefix before the GLZ header
                if image_data.len() < 4 {
                    warn_once!(
                        "display:decode_failure:glz:short_data",
                        "display: GLZ image data too short"
                    );
                    None
                } else {
                    match decompress_glz_and_insert(&image_data[4..], &self.glz_dictionary).await {
                        Ok(img) => Some(img),
                        Err(e) => {
                            warn_once!(
                                "display:decode_failure:glz:decompress_failed",
                                "display: GLZ decompression failed: {}",
                                e
                            );
                            None
                        }
                    }
                }
            }
            Some(ImageType::LzRgb) => {
                // Skip 4-byte data_size prefix before the LZ header
                if image_data.len() < 4 {
                    warn_once!(
                        "display:decode_failure:lz:short_data",
                        "display: LZ image data too short"
                    );
                    None
                } else {
                    match decompress_lz(&image_data[4..]) {
                        Ok(img) => Some(img),
                        Err(e) => {
                            warn_once!(
                                "display:decode_failure:lz:decompress_failed",
                                "display: LZ decompression failed: {}",
                                e
                            );
                            None
                        }
                    }
                }
            }
            Some(ImageType::ZlibGlzRgb) => {
                // Zlib-compressed GLZ data: glz_data_size (u32 LE) +
                // compressed_size (u32 LE) + zlib-compressed GLZ stream
                if image_data.len() < 8 {
                    warn_once!(
                        "display:decode_failure:zlib_glz:short_data",
                        "display: ZLIB_GLZ_RGB data too short"
                    );
                    None
                } else {
                    let declared_glz_size = read_u32_le(image_data, 0) as usize;
                    let zlib_size = read_u32_le(image_data, 4) as usize;

                    let zlib_data = &image_data[8..8 + zlib_size.min(image_data.len() - 8)];
                    match inflate_glz_stream(
                        zlib_data,
                        declared_glz_size,
                        img_desc.width as usize,
                        img_desc.height as usize,
                    ) {
                        Ok(glz_data) => {
                            match decompress_glz_and_insert(&glz_data, &self.glz_dictionary).await {
                                Ok(img) => Some(img),
                                Err(e) => {
                                    warn_once!(
                                        "display:decode_failure:zlib_glz:glz_failed",
                                        "display: ZLIB_GLZ_RGB GLZ decompression failed: {}",
                                        e
                                    );
                                    None
                                }
                            }
                        }
                        Err(InflateGlzError::DimensionsRefused) => {
                            warn_once!(
                                "display:decode_failure:zlib_glz:dimensions_refused",
                                "display: ZLIB_GLZ_RGB image dimensions refused: {}x{}",
                                img_desc.width,
                                img_desc.height
                            );
                            None
                        }
                        Err(InflateGlzError::DeclaredTooLarge) => {
                            warn_once!(
                                "display:decode_failure:zlib_glz:declared_too_large",
                                "display: ZLIB_GLZ_RGB declared GLZ size {} exceeds limit for {}x{}",
                                declared_glz_size,
                                img_desc.width,
                                img_desc.height
                            );
                            None
                        }
                        Err(InflateGlzError::ExceedsDeclared) => {
                            warn_once!(
                                "display:decode_failure:zlib_glz:inflate_too_large",
                                "display: ZLIB_GLZ_RGB inflated past its declared GLZ size {}",
                                declared_glz_size
                            );
                            None
                        }
                        Err(InflateGlzError::SizeMismatch { inflated }) => {
                            warn_once!(
                                "display:decode_failure:zlib_glz:size_mismatch",
                                "display: ZLIB_GLZ_RGB declared GLZ size {} but inflated {} bytes",
                                declared_glz_size,
                                inflated
                            );
                            None
                        }
                        Err(InflateGlzError::Zlib(e)) => {
                            warn_once!(
                                "display:decode_failure:zlib_glz:zlib_failed",
                                "display: ZLIB_GLZ_RGB zlib decompression failed: {}",
                                e
                            );
                            None
                        }
                    }
                }
            }
            Some(ImageType::Lz4) => {
                // LZ4: BinaryData wrapper (4-byte data_size, then a
                // top-down byte, a bitmap format byte and big-endian
                // length-prefixed LZ4 blocks, which the decoder reads).
                if let Ok(lz4_data) = BinaryData::read_data(&mut BoundedReader::new(image_data)) {
                    let decoded = decompress_spice_lz4(
                        lz4_data,
                        img_desc.width as usize,
                        img_desc.height as usize,
                    );
                    // The decoder logs which check failed; this records
                    // the gap once a session.
                    if decoded.is_none() {
                        warn_once!(
                            "display:decode_failure:lz4:decode_failed",
                            "display: LZ4 decode failed ({}x{})",
                            img_desc.width,
                            img_desc.height
                        );
                    }
                    decoded
                } else {
                    // Shorter than its size field, or than the size it
                    // declares.
                    warn_once!(
                        "display:decode_failure:lz4:short_data",
                        "display: LZ4 data too short"
                    );
                    None
                }
            }
            Some(ImageType::FromCache) | Some(ImageType::FromCacheLossless) => {
                // FromCacheLossless names an entry the server knows is
                // lossless, either sent that way or since replaced through
                // CACHE_REPLACE_ME, so it is the same lookup.
                if let Some(pixels) = self.image_cache.get(&img_desc.image_id) {
                    // The cache holds pixels without dimensions, so these
                    // come from the descriptor and the server can name
                    // any size for a cached id. Check the fit before
                    // cloning, so a mismatched id cannot make every draw
                    // copy a large buffer only to throw it away; the
                    // constructor's own check stays as the backstop.
                    let cached_len = pixels.len();
                    let fits = limits::rgba_len(img_desc.width as usize, img_desc.height as usize)
                        == Some(cached_len);
                    let image = if fits {
                        DecompressedImage::new(
                            img_desc.width,
                            img_desc.height,
                            pixels.clone(),
                            img_desc.image_id,
                        )
                    } else {
                        None
                    };
                    if image.is_none() {
                        warn_once!(
                            "display:decode_failure:from_cache:size_mismatch",
                            "display: cached image {} is {} bytes, does not fit {}x{}",
                            img_desc.image_id,
                            cached_len,
                            img_desc.width,
                            img_desc.height
                        );
                    }
                    image
                } else {
                    warn_once!(
                        "display:decode_failure:from_cache:miss",
                        "display: image {} not in cache",
                        img_desc.image_id
                    );
                    None
                }
            }
            Some(ImageType::Jpeg) => {
                // JPEG: BinaryData wrapper (4-byte data_size + JPEG stream).
                // Route through the per-platform `JpegDecoder` selected in
                // `best_for_platform()` (ImageIO / WIC / mozjpeg / pure-Rust)
                // rather than the `image` crate's pure-Rust path. Session 006
                // measured the old path at ~263 ms / frame at 1920×1472 on a
                // Mac that has ImageIO available.
                if let Ok(jpeg_data) = BinaryData::read_data(&mut BoundedReader::new(image_data)) {
                    let decoded = self.jpeg_decoder.decode(jpeg_data).and_then(|dec| {
                        DecompressedImage::new(dec.width, dec.height, dec.rgba, img_desc.image_id)
                    });
                    // `new` refusing is a backstop: `DecodedJpeg` already
                    // applied `rgba_len`.
                    if decoded.is_none() {
                        warn_once!(
                            "display:decode_failure:jpeg:decode_failed",
                            "display: JPEG decode failed (backend {})",
                            self.jpeg_decoder.name()
                        );
                    }
                    decoded
                } else {
                    // Shorter than its size field, or than the size it
                    // declares.
                    warn_once!(
                        "display:decode_failure:jpeg:short_data",
                        "display: JPEG data too short"
                    );
                    None
                }
            }
            Some(ImageType::Quic) => {
                if image_data.len() < 4 {
                    warn_once!(
                        "display:decode_failure:quic:short_data",
                        "display: QUIC data too short"
                    );
                    None
                } else {
                    let data_size = read_u32_le(image_data, 0) as usize;
                    let quic_data = &image_data[4..4 + data_size.min(image_data.len() - 4)];
                    let decoded =
                        quic_decode(quic_data, img_desc.width, img_desc.height).and_then(|rgba| {
                            DecompressedImage::new(
                                img_desc.width,
                                img_desc.height,
                                rgba,
                                img_desc.image_id,
                            )
                        });
                    // `new` refusing is a backstop: `quic_decode` already
                    // applied `rgba_len`.
                    if decoded.is_none() {
                        warn_once!(
                            "display:decode_failure:quic:decode_failed",
                            "display: QUIC decode failed"
                        );
                    }
                    decoded
                }
            }
            Some(ImageType::LzPalette) => {
                warn_once!(
                    "display:decode_failure:lz_palette:unsupported",
                    "display: LzPalette images require palette data (not yet implemented), \
                     id={}",
                    img_desc.image_id
                );
                None
            }
            Some(ImageType::Surface) => {
                warn_once!(
                    "display:decode_failure:surface:unsupported",
                    "display: Surface-to-surface copy (not yet implemented), id={}",
                    img_desc.image_id
                );
                None
            }
            Some(ImageType::JpegAlpha) => {
                decode_jpeg_alpha(self.jpeg_decoder.as_ref(), img_desc, image_data)
            }
            None => {
                warn_once!(
                    "display:decode_failure:image_type:unknown",
                    "display: unknown image type byte: {}",
                    img_desc.image_type
                );
                None
            }
        };

        // Record this decode attempt in the snapshot history.
        let is_from_cache = matches!(
            image_type,
            Some(ImageType::FromCache) | Some(ImageType::FromCacheLossless)
        );
        let decode_duration_us = if is_from_cache {
            0
        } else {
            u32::try_from(decode_start.elapsed().as_micros()).unwrap_or(u32::MAX)
        };
        self.record_decode(DecodeResult {
            image_type: format!("{:?}", image_type),
            image_id: img_desc.image_id,
            width: img_desc.width,
            height: img_desc.height,
            from_cache: is_from_cache,
            success: decompressed.is_some(),
            timestamp_secs: self.traffic.elapsed().as_secs_f64(),
            decode_duration_us,
        });

        // Each way of producing no pixels has already fired its own
        // warn_once! above, so this per-image line stays at debug.
        if decompressed.is_none() {
            debug!(
                "display: {}: no pixels produced for type={:?}",
                op_name, image_type
            );
        }

        if let Some(img) = decompressed {
            let is_glz = matches!(
                image_type,
                Some(ImageType::GlzRgb) | Some(ImageType::ZlibGlzRgb)
            );
            // The id to report the image under. A GLZ image's comes from
            // its own header, and names its entry in the GLZ dictionary.
            // Every other image is known by its descriptor's id: some
            // decoders (LZ, LZ4) do not set one.
            let image_id = if is_glz {
                img.image_id
            } else {
                img_desc.image_id
            };
            if is_glz {
                // Decoding it has put it in the shared dictionary, which
                // cross-frame references depend on.
                //
                // Evict images outside the sliding window. The server
                // only generates cross-frame references to images
                // within win_head_dist of the current image_id.
                if img.win_head_dist > 0 {
                    let oldest_valid = img.image_id.saturating_sub(img.win_head_dist as u64);
                    let evicted = self.glz_dictionary.evict_older_than(oldest_valid);
                    if evicted > 0 {
                        debug!(
                            "display: glz eviction: removed {} entries older than id {} \
                             (win_head_dist={}, dict now {})",
                            evicted,
                            oldest_valid,
                            img.win_head_dist,
                            self.glz_dictionary.len()
                        );
                    }
                }
            }
            if (img_desc.flags & (IMAGE_FLAGS_CACHE_ME | IMAGE_FLAGS_CACHE_REPLACE_ME)) != 0 {
                // Whatever the image's type, a later FromCache names it
                // by its descriptor's id. insert() replaces an existing
                // entry, which is all CACHE_REPLACE_ME asks for.
                let _ = self
                    .image_cache
                    .insert(img_desc.image_id, img.pixels.clone());
            }

            // Such a blend paints nothing, and was only decoded for the
            // cache or the GLZ dictionary, which have the image by now.
            if matches!(composite, CompositeMode::AlphaBlend { alpha: 0 }) {
                return Ok(());
            }

            let mut out_width = img.width;
            let mut out_height = img.height;
            let mut out_pixels = img.pixels;

            let crop_w = src_right.saturating_sub(src_left);
            let crop_h = src_bottom.saturating_sub(src_top);
            if crop_w > 0
                && crop_h > 0
                && (src_left != 0 || src_top != 0 || crop_w != out_width || crop_h != out_height)
            {
                let src_w = out_width as usize;
                let src_h = out_height as usize;
                let left_px = (src_left as usize).min(src_w);
                let top_px = (src_top as usize).min(src_h);
                let right_px = (src_right as usize).min(src_w);
                let bottom_px = (src_bottom as usize).min(src_h);

                // In bounds for any source rect: DecompressedImage
                // guarantees out_pixels is src_w * src_h * 4 bytes, and
                // the rect has just been clamped to src_w x src_h.
                if right_px > left_px && bottom_px > top_px {
                    let new_w = right_px - left_px;
                    let new_h = bottom_px - top_px;
                    let mut cropped = vec![0u8; new_w * new_h * 4];
                    for y in 0..new_h {
                        let src_off = ((top_px + y) * src_w + left_px) * 4;
                        let dst_off = y * new_w * 4;
                        cropped[dst_off..dst_off + new_w * 4]
                            .copy_from_slice(&out_pixels[src_off..src_off + new_w * 4]);
                    }
                    out_width = new_w as u32;
                    out_height = new_h as u32;
                    out_pixels = cropped;
                }
            }

            // The primary surface has no alpha to copy into, but guests
            // leave some in the images they draw on it, and frontends
            // would show it. A blend needs it, as may a later one from
            // the cache or from another surface, so those keep theirs.
            if base.surface_id == PRIMARY_SURFACE_ID
                && !matches!(composite, CompositeMode::AlphaBlend { .. })
            {
                for px in out_pixels.as_chunks_mut::<4>().0 {
                    px[3] = 255;
                }
            }

            let (dest_left, dest_top, _, _) = ltrb(&base.bbox);
            let dest_right = dest_left.saturating_add(out_width);
            let dest_bottom = dest_top.saturating_add(out_height);

            let dest = (dest_left, dest_top, dest_right, dest_bottom);
            let Some(clip) = event_clip(base, dest, op_name) else {
                return Ok(());
            };
            if !clip.is_empty() {
                for (il, it, ir, ib) in clip {
                    // event_clip's rectangles are disjoint and inside the
                    // destination box, which is at most out_width x
                    // out_height (less where saturating_add clipped it), so
                    // like the crop above each sub-copy stays inside
                    // out_pixels, and together they copy at most the
                    // image once.
                    let sub_w = (ir - il) as usize;
                    let sub_h = (ib - it) as usize;
                    let x_off = (il - dest_left) as usize;
                    let y_off = (it - dest_top) as usize;
                    let out_w_usize = out_width as usize;
                    let mut sub_pixels = vec![0u8; sub_w * sub_h * 4];

                    for y in 0..sub_h {
                        let src_off = ((y_off + y) * out_w_usize + x_off) * 4;
                        let dst_off = y * sub_w * 4;
                        sub_pixels[dst_off..dst_off + sub_w * 4]
                            .copy_from_slice(&out_pixels[src_off..src_off + sub_w * 4]);
                    }

                    self.events
                        .emit(build_image_event(
                            composite,
                            self.channel_id,
                            base.surface_id,
                            il,
                            it,
                            sub_w as u32,
                            sub_h as u32,
                            sub_pixels,
                            image_id,
                            self.traffic.elapsed().as_secs_f64(),
                        ))
                        .await;
                }
            } else {
                self.events
                    .emit(build_image_event(
                        composite,
                        self.channel_id,
                        base.surface_id,
                        dest_left,
                        dest_top,
                        out_width,
                        out_height,
                        out_pixels,
                        image_id,
                        self.traffic.elapsed().as_secs_f64(),
                    ))
                    .await;
            }
        }

        Ok(())
    }
}
