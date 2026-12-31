#![no_main]

use libfuzzer_sys::fuzz_target;
use shakenfist_spice_compression::decompress_lz_alpha;
use shakenfist_spice_protocol::constants::jpeg_alpha_flags;
use shakenfist_spice_protocol::messages::JpegAlphaHeader;
use shakenfist_spice_protocol::reader::BoundedReader;

// A JPEG_ALPHA image comes from the server, which may be hostile. Its header
// and the header of the alpha stream inside it each refuse nearly all random
// input, so there are two halves: the raw input as a whole image, then as the
// body behind an alpha header that is always good, which is what gets the
// fuzzer to the decoder. Besides "never panics", whatever is accepted must be
// one byte for each pixel, as the renderer pairs them with the JPEG's.
fuzz_target!(|data: &[u8]| {
    if let Ok((header, jpeg, alpha)) = JpegAlphaHeader::read_data(&mut BoundedReader::new(data)) {
        assert_eq!(jpeg.len(), header.jpeg_size as usize);
        assert_eq!(jpeg.len() + alpha.len(), header.data_size as usize);
        let top_down = header.flags & jpeg_alpha_flags::TOP_DOWN != 0;
        if let Ok(alpha) = decompress_lz_alpha(alpha, 16, 16, top_down) {
            assert_eq!(alpha.len(), 16 * 16);
        }
    }

    // Width, height (each plus one, so 1 to 256) and row order.
    let Some((&[width, height, order], body)) = data.split_first_chunk::<3>() else {
        return;
    };
    let (width, height) = (u32::from(width) + 1, u32::from(height) + 1);
    let top_down = order & 1 != 0;
    let mut stream = b"  ZL".to_vec();
    // Version 1.1, type XXXA, then the size, stride and row order.
    for value in [
        0x0001_0001,
        10,
        width,
        height,
        width * 4,
        u32::from(top_down),
    ] {
        stream.extend_from_slice(&value.to_be_bytes());
    }
    stream.extend_from_slice(body);
    if let Ok(alpha) = decompress_lz_alpha(&stream, width, height, top_down) {
        assert_eq!(alpha.len(), (width * height) as usize);
    }
});
