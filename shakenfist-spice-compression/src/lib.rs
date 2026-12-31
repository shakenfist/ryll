//! The image and video codecs a SPICE client and a SPICE server
//! need, in pure Rust where that is possible.
//!
//! # Decoding
//!
//! The four image-stream decompression algorithms, each in pure
//! Rust: QUIC (the SPICE wavelet/arithmetic codec, not the QUIC
//! transport protocol), GLZ (dictionary-based cross-frame LZ), LZ
//! (single-frame LZ) and LZ4.
//!
//! Then JPEG, through whichever backend the platform offers (the
//! `jpeg` module: ImageIO on macOS, WIC on Windows, VA-API or
//! libjpeg-turbo on Linux, with a pure-Rust fallback everywhere);
//! and the video streams a display channel carries (the `video`
//! module): MJPEG over that JPEG backend, and H.264 through
//! openh264.
//!
//! Those two are named without links on purpose: both modules are
//! behind the `jpeg` feature, and an intra-doc link to a
//! feature-gated item is an unresolved link in the documentation of
//! a build that leaves the feature off.
//!
//! # Encoding
//!
//! What a SPICE server needs to produce the above, behind the
//! `encode` feature: LZ4 and JPEG for images, H.264 for video
//! streams. Independent of the decoders, so a server-role consumer
//! can take the encoders alone.
//!
//! # Features
//!
//! Every codec is behind its own feature, and the default set is
//! `quic`, `glz`, `lz`, `lz4`, `jpeg`, `mozjpeg` and `h264-decode`
//! -- the decoders a client needs. `encode` is not in it. Each
//! feature names the dependencies its modules use and nothing else,
//! so a consumer who disables the default features and opts into a
//! subset builds that subset: notably, neither openh264's C++ nor
//! libjpeg-turbo's C is compiled for a build that leaves the
//! features needing them off.
//!
//! # What a decoder returns, and why they differ
//!
//! `decompress_glz`, `decompress_glz_and_insert`, `decompress_lz` and `decompress_spice_lz4`
//! return a [`DecompressedImage`]. `quic_decode` returns
//! `Option<Vec<u8>>`, and the `JpegDecoder` implementations return a
//! `DecodedJpeg` of pixels and dimensions, leaving the wrapping to
//! the caller. `decompress_lz_alpha` returns a single plane, one byte
//! for each pixel. This is deliberate and will not be unified
//! ([shakenfist/ryll#697](https://github.com/shakenfist/ryll/issues/697)).
//!
//! The reason is that [`DecompressedImage`] is GLZ's output shape
//! rather than a common decoder contract. Beyond the pixels and
//! their dimensions it carries `image_id` and `win_head_dist`, which
//! are the GLZ dictionary's business: GLZ reads both from the image
//! header it parses, and a consumer needs them to know the image by
//! its own id and to evict the entries that have fallen out of the
//! sliding window. LZ and LZ4 have no such metadata and return
//! `image_id: 0`, which the consumer must not read -- the SPICE
//! display channel takes the descriptor's id for every non-GLZ
//! image.
//!
//! So making QUIC return the struct would mean a fourth placeholder,
//! or an `image_id` argument a QUIC decoder has no use for, in
//! exchange for a uniformity that is already notional. It would also
//! be a breaking change to a published API -- the workspace crates
//! are past their first release -- and `DecodedJpeg` would still be
//! the odd one out.
//!
//! The rule to take from this: a decoder returns its pixels, and the
//! GLZ metadata travels only where GLZ produces it.
//!
//! Extracted from the
//! [ryll](https://github.com/shakenfist/ryll) SPICE client.

pub mod byte_bounded_lru;

mod dimensions;

pub mod limits;

#[cfg(any(feature = "glz", feature = "jpeg", feature = "lz4", feature = "quic"))]
mod log_once;

#[cfg(feature = "encode")]
pub mod encode;

#[cfg(feature = "glz")]
pub mod glz;

#[cfg(feature = "jpeg")]
pub mod jpeg;

#[cfg(feature = "lz")]
pub mod lz;

#[cfg(feature = "lz4")]
pub mod lz4;

#[cfg(feature = "quic")]
pub mod quic;

/// Video decoder abstraction for SPICE video streams.
///
/// The `video` module is gated on the `jpeg` feature because
/// [`video::MJpegVideoDecoder`] depends on [`jpeg::JpegDecoder`].
/// Enabling the default feature set (which includes `jpeg`)
/// makes the entire module available.
#[cfg(feature = "jpeg")]
pub mod video;

pub use byte_bounded_lru::{ByteBoundedLru, InsertOutcome, RefusedReason};

pub use dimensions::even_dimensions;
pub use limits::{rgba_len, MAX_IMAGE_DIMENSION, MAX_IMAGE_PIXELS};

#[cfg(feature = "encode")]
pub use encode::{
    encode_spice_jpeg, encode_spice_lz4, target_bitrate_bps, Bgrx, H264Config, H264Content,
    H264Encoder, H264Frame, H264RateControl, Rgbx,
};

#[cfg(feature = "glz")]
pub use glz::{decompress_glz, decompress_glz_and_insert, GlzDictionary};

#[cfg(feature = "jpeg")]
pub use jpeg::{best_for_platform, DecodedJpeg, JpegDecoder, JpegDecoderRsDecoder};

#[cfg(feature = "jpeg")]
pub use video::{
    for_stream, DecodedFrame, MJpegVideoDecoder, VideoDecoder, VideoDecoderError,
    SPICE_VIDEO_CODEC_TYPE_H264, SPICE_VIDEO_CODEC_TYPE_MJPEG,
};

#[cfg(feature = "mozjpeg")]
pub use jpeg::MozJpegDecoder;

#[cfg(all(feature = "jpeg", target_os = "macos"))]
pub use jpeg::ImageIoDecoder;

#[cfg(all(feature = "jpeg", target_os = "windows"))]
pub use jpeg::WicDecoder;

#[cfg(all(feature = "jpeg", feature = "mozjpeg", target_os = "linux"))]
pub use jpeg::VaapiDecoder;

#[cfg(feature = "lz")]
pub use lz::{decompress_lz, decompress_lz_alpha};

#[cfg(feature = "lz4")]
pub use lz4::decompress_spice_lz4;

#[cfg(feature = "quic")]
pub use quic::quic_decode;

/// A decompressed SPICE image: raw RGBA pixels plus their
/// dimensions and, for GLZ, the dictionary metadata its header
/// carries.
///
/// Returned by the GLZ, LZ and LZ4 decoders. It is GLZ's output
/// shape, not a contract every decoder in this crate meets: see
/// "What a decoder returns, and why they differ" in the crate
/// documentation.
///
/// Invariant: `width` and `height` pass [`limits::rgba_len`], and
/// `pixels.len()` is exactly the length it returns. Every
/// consumer indexes `pixels` from the dimensions, so a buffer that
/// disagrees with them is an out-of-bounds slice waiting to happen
/// (issue #174). The constructors enforce this, which is why they
/// return `Option`.
///
/// This struct is `#[non_exhaustive]` so additional metadata
/// fields may be added in future minor releases without
/// breaking consumers, and so code outside this crate cannot
/// build one with a struct literal and bypass the invariant.
/// Construct via [`DecompressedImage::new`] or
/// [`DecompressedImage::new_glz`]. The fields stay public for
/// reading; code that mutates them is responsible for keeping the
/// invariant.
#[derive(Debug)]
#[non_exhaustive]
pub struct DecompressedImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    /// From the GLZ decoder, the image's id in the shared GLZ
    /// dictionary, read from the GLZ header. **Zero, and meaningless,
    /// from this crate's other decoders**: `decompress_lz` and
    /// `decompress_spice_lz4` have no id to report, so a consumer
    /// takes a non-GLZ image's id from wherever it learned the image
    /// was coming. Built with [`DecompressedImage::new`], it is
    /// whatever the caller passed: the SPICE display channel passes
    /// its image descriptor's id, which a later `FromCache` names.
    pub image_id: u64,
    /// GLZ sliding-window distance: images older than
    /// `image_id - win_head_dist` may be evicted from the
    /// shared dictionary. Zero for non-GLZ images.
    pub win_head_dist: u32,
}

impl DecompressedImage {
    /// Construct a new [`DecompressedImage`] from its core
    /// fields. Sets `win_head_dist` to 0 (non-GLZ default).
    ///
    /// Returns `None` when the dimensions are refused by
    /// [`limits::rgba_len`] or `pixels.len()` is not the length it
    /// returns. Both mean the buffer and the dimensions disagree,
    /// or the image is larger than any decoder may produce, and
    /// either way the image must be dropped rather than painted.
    pub fn new(width: u32, height: u32, pixels: Vec<u8>, image_id: u64) -> Option<Self> {
        Self::new_glz(width, height, pixels, image_id, 0)
    }

    /// Construct a GLZ [`DecompressedImage`] with a
    /// `win_head_dist` for dictionary eviction.
    ///
    /// Refuses the same inputs as [`DecompressedImage::new`].
    pub fn new_glz(
        width: u32,
        height: u32,
        pixels: Vec<u8>,
        image_id: u64,
        win_head_dist: u32,
    ) -> Option<Self> {
        if limits::rgba_len(width as usize, height as usize) != Some(pixels.len()) {
            return None;
        }
        Some(Self {
            width,
            height,
            pixels,
            image_id,
            win_head_dist,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_accepts_a_correctly_sized_buffer() {
        let img = DecompressedImage::new(3, 2, vec![0xAB; 3 * 2 * 4], 7).expect("exact length");
        assert_eq!((img.width, img.height, img.image_id), (3, 2, 7));
        assert_eq!(img.pixels.len(), 24);
        assert_eq!(img.win_head_dist, 0);

        let img = DecompressedImage::new_glz(3, 2, vec![0; 24], 7, 5).expect("exact length");
        assert_eq!(img.win_head_dist, 5);
    }

    /// The #174 shape: a small buffer paired with large
    /// dimensions. Consumers slice `pixels` from the dimensions,
    /// so accepting this would panic downstream.
    #[test]
    fn new_refuses_a_buffer_that_disagrees_with_the_dimensions() {
        assert!(DecompressedImage::new(3, 2, vec![0; 3 * 2 * 4 - 4], 0).is_none());
        assert!(DecompressedImage::new(3, 2, vec![0; 3 * 2 * 4 + 4], 0).is_none());
        assert!(DecompressedImage::new(10000, 10000, vec![0; 2 * 2 * 4], 0).is_none());
        assert!(DecompressedImage::new_glz(3, 2, Vec::new(), 0, 0).is_none());
    }

    #[test]
    fn new_refuses_dimensions_the_limits_refuse() {
        assert!(DecompressedImage::new(0, 0, Vec::new(), 0).is_none());
        assert!(DecompressedImage::new(0, 2, Vec::new(), 0).is_none());
        assert!(DecompressedImage::new_glz(0, 0, Vec::new(), 0, 0).is_none());
        // u32::MAX x 1 would need 16 GiB to match; the dimension
        // check refuses it whatever the buffer holds.
        assert!(DecompressedImage::new(u32::MAX, 1, vec![0; 4], 0).is_none());
    }
}
