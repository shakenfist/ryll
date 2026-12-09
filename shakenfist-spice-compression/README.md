# shakenfist-spice-compression

Pure-Rust implementations of the SPICE image-stream
decompression algorithms, with optional LZ4, JPEG and H.264 encoders
for servers (see the Encoders item below):

- **QUIC** — the SPICE wavelet/arithmetic codec (not the QUIC
  transport protocol). Feature `quic` (default).
- **GLZ** — dictionary-based cross-frame LZ with a shared
  `GlzDictionary` and notify-based cross-frame reference
  resolution. Feature `glz` (default), pulls in `tokio`.
- **LZ** — single-frame LZ. Feature `lz` (default).
- **LZ4** — SPICE's LZ4 image format (a format byte, then dependent
  raw LZ4 blocks with big-endian lengths, decoded with `lz4_flex`).
  Feature `lz4` (default), pulls in `lz4_flex`.
- **Encoders** — feature `encode` (off by default, independent of
  the decoder features), for SPICE servers. They take a borrowed
  `Bgrx` image: LZ4 (`encode_spice_lz4`), baseline 4:2:0 JPEG
  (`encode_spice_jpeg`, via the pure-Rust `jpeg-encoder`), and H.264
  video streams (`H264Encoder`, via openh264), whose bitrate and
  frame rate can change while it runs. Its `H264Content` says
  whether the frames are a desktop or a moving picture, which
  decides how openh264 holds the bitrate: a stream of video should
  be encoded as `Video`. Build an `H264Config` with
  `H264Config::new` and then set its fields. It and both its enums
  are `#[non_exhaustive]`, so a struct literal won't compile and a
  `match` needs a wildcard arm.

The crate name covers both directions. Decompression is the
default; compression is opt-in through `encode`.

## Return types

`decompress_glz`, `decompress_lz`, and `decompress_spice_lz4`
return a `DecompressedImage { width, height, pixels: Vec<u8>,
image_id, win_head_dist }` (directly, inside `Option`, or
inside `Result` depending on the codec). `quic_decode` returns
`Option<Vec<u8>>` and a `JpegDecoder` returns a `DecodedJpeg`,
both leaving the wrapping to the caller.

That difference is deliberate. `DecompressedImage` is GLZ's
output shape rather than a contract every decoder meets:
`image_id` and `win_head_dist` are the GLZ dictionary's
metadata, read from the GLZ header, and LZ and LZ4 return
`image_id: 0` because they have no id to report. A consumer
takes a non-GLZ image's id from wherever it learned the image
was coming -- the SPICE display channel uses its image
descriptor's id. A decoder returns its pixels; the GLZ metadata
travels only where GLZ produces it.

The struct is `#[non_exhaustive]`; construct via
`DecompressedImage::new(...)` (sets `win_head_dist` to 0) or
`DecompressedImage::new_glz(...)` for GLZ images. Both return
`Option<DecompressedImage>`, and return `None` unless
`pixels.len()` equals `limits::rgba_len(width, height)`.

## Limits

The `limits` module holds `MAX_IMAGE_DIMENSION`,
`MAX_IMAGE_PIXELS` and `rgba_len(width, height)`. Image
dimensions on the wire are attacker-controlled, so every decoder
checks them against these caps before allocating its RGBA output,
and `rgba_len` is the checked way to size an RGBA buffer. Decoders
that wrap a codec library (H.264, and the WIC and ImageIO JPEG
backends) only learn the dimensions after the library has parsed
the frame. For the JPEG backends the RGBA output is still capped,
but the library's own intermediate buffers rely on its own limits.

## Usage

```rust,ignore
use shakenfist_spice_compression::{
    decompress_glz, DecompressedImage, GlzDictionary,
};

// Shared GLZ dictionary across all display channels.
let dict = GlzDictionary::new();

// Decompress a GLZ image from wire bytes.
let image: DecompressedImage =
    decompress_glz(glz_bytes, &dict).await?;

// Insert into dictionary for cross-frame references.
// This also notifies any waiters blocked on this image.
dict.insert(image.image_id, image.pixels.clone());
# Ok::<(), anyhow::Error>(())
```

## Source

Extracted from the
[ryll](https://github.com/shakenfist/ryll) SPICE client.
Internal consumers within the shakenfist project (ryll and
the planned Rust rewrite of the kerbside SPICE proxy) depend
on this crate via workspace paths; external consumers should
use `cargo add shakenfist-spice-compression`.

## License

Apache-2.0
