/// GLZ decompression algorithm
///
/// GLZ is a dictionary-based compression scheme that can reference:
/// 1. Pixels within the current image (back-references)
/// 2. Pixels from previously decompressed images (cross-frame references)
use anyhow::{anyhow, Result};
use byteorder::{BigEndian, ReadBytesExt};
use lru::LruCache;
use std::io::{Cursor, Read};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use crate::byte_bounded_lru::ByteBoundedLru;
use crate::log_once::warn_once;
use crate::{limits, DecompressedImage};

const GLZ_MAGIC: &[u8; 4] = b"  ZL";
const LZ_MAX_COPY: u8 = 32;
/// Total timeout for a cross-frame reference miss (ms).
const CROSS_REF_TIMEOUT_MS: u64 = 100;

/// Number of cap-evicted image ids remembered as tombstones.
///
/// A tombstone only has to outlive the window in which a frame can
/// still reference the image the cap dropped, which is a handful of
/// frames — the sliding window the server encodes against is far
/// shorter than this. 4096 ids cost tens of KiB against a
/// dictionary cap measured in hundreds of MiB, and the set is
/// itself a bounded LRU, so it cannot grow into the unbounded cache
/// the byte cap exists to prevent. Forgetting a tombstone is safe:
/// the reference just falls back to the old wait-and-timeout path.
const EVICTED_ID_TOMBSTONES: usize = 4096;

/// Default byte cap for [`GlzDictionary`] when constructed via
/// [`GlzDictionary::new`] / [`Default`].  The CLI wiring in
/// `ryll` passes an explicit cap via [`GlzDictionary::with_cap`];
/// this default exists for tests and other callers that don't
/// need a specific bound.
pub const DEFAULT_GLZ_DICT_CAP_BYTES: usize = 256 * 1024 * 1024;

/// Shared GLZ image dictionary with a notification mechanism
/// so cross-frame references can wake immediately when a
/// referenced image is inserted by another channel.
///
/// Backed by a byte-bounded LRU ([`ByteBoundedLru`]) so the
/// dictionary cannot grow without bound on workloads where the
/// server never sends a sliding-window `inval_*`.  See
/// `docs/plans/PLAN-stream-caps-and-flap.md` for the motivating
/// session traces.
pub struct GlzDictionary {
    images: Mutex<ByteBoundedLru>,
    notify: tokio::sync::Notify,
    /// Image ids the byte cap has evicted, most recent
    /// `EVICTED_ID_TOMBSTONES` kept.  A cross-frame reference to
    /// one of these can fail immediately instead of waiting out
    /// `CROSS_REF_TIMEOUT_MS`; see [`GlzDictionary::was_evicted`].
    evicted_ids: Mutex<LruCache<u64, ()>>,
    /// Whether the first cap-driven eviction has been logged at
    /// info level this session.  Subsequent evictions log at debug
    /// to avoid spamming on high-rate workloads.
    first_eviction_logged: Mutex<bool>,
    /// Cross-image references skipped without waiting because the
    /// image that referenced them had already spent its wait budget;
    /// see [`GlzDictionary::cross_refs_abandoned`].
    cross_refs_abandoned: AtomicU64,
}

impl GlzDictionary {
    /// Create a new empty dictionary with the default byte cap
    /// ([`DEFAULT_GLZ_DICT_CAP_BYTES`]).
    pub fn new() -> Self {
        Self::with_cap(DEFAULT_GLZ_DICT_CAP_BYTES)
    }

    /// Create a new empty dictionary with an explicit byte cap.
    pub fn with_cap(cap_bytes: usize) -> Self {
        Self::from_lru(ByteBoundedLru::new(cap_bytes))
    }

    /// Create a dictionary with an explicit entry cap as well as a
    /// byte cap, for tests of the byte-cap arithmetic at small caps.
    ///
    /// [`with_cap`][Self::with_cap] derives the entry cap from the
    /// byte cap, which is what production wants; see
    /// [`ByteBoundedLru::with_caps`] for why a test that means to
    /// exercise the byte cap has to say so.
    #[cfg(test)]
    fn with_caps(cap_bytes: usize, max_entries: usize) -> Self {
        Self::from_lru(ByteBoundedLru::with_caps(cap_bytes, max_entries))
    }

    /// The one initialiser, so a new field is added in one place and
    /// the test-only constructor cannot drift from the production one.
    fn from_lru(images: ByteBoundedLru) -> Self {
        Self {
            images: Mutex::new(images),
            notify: tokio::sync::Notify::new(),
            evicted_ids: Mutex::new(LruCache::new(
                NonZeroUsize::new(EVICTED_ID_TOMBSTONES).expect("tombstone capacity is non-zero"),
            )),
            first_eviction_logged: Mutex::new(false),
            cross_refs_abandoned: AtomicU64::new(0),
        }
    }

    /// Insert an image into the dictionary and wake any
    /// waiters blocked on a cross-frame reference.
    ///
    /// May evict the least-recently-used entries to keep total
    /// bytes within the configured cap.  Evicted ids are
    /// tombstoned so later cross-frame references to them fail
    /// fast rather than waiting for an image that is not coming
    /// back; inserting an id clears any tombstone it had.
    pub fn insert(&self, image_id: u64, pixels: Vec<u8>) {
        let mut evicted_keys: Vec<u64> = Vec::new();
        let outcome = self
            .images
            .lock()
            .expect("lock poisoned")
            .insert_recording_evicted(image_id, pixels, &mut evicted_keys);

        {
            let mut tombstones = self.evicted_ids.lock().expect("lock poisoned");
            for id in &evicted_keys {
                tombstones.put(*id, ());
            }
            // This id is live again, so it is no longer a dead end.
            tombstones.pop(&image_id);
        }

        if let crate::byte_bounded_lru::InsertOutcome::InsertedAfterEviction {
            evicted,
            freed_bytes,
        } = outcome
        {
            let mut logged = self.first_eviction_logged.lock().expect("lock poisoned");
            if !*logged {
                *logged = true;
                let cap_mib =
                    self.images.lock().expect("lock poisoned").cap_bytes() / (1024 * 1024);
                tracing::info!(
                    "glz_dictionary: cap {} MiB reached; oldest entries will be evicted",
                    cap_mib,
                );
            } else {
                tracing::debug!(evicted, freed_bytes, "glz_dictionary: evicted LRU entries",);
            }
        }
        self.notify.notify_waiters();
    }

    /// Whether `image_id` was dropped by the dictionary's byte cap
    /// and is not back.
    ///
    /// A cross-frame reference to such an id is provably futile:
    /// the image was in the dictionary once, so no other channel is
    /// about to insert it, and blocking on the notify would burn
    /// the whole `CROSS_REF_TIMEOUT_MS` per missing reference.
    /// Only cap-driven evictions are tombstoned — a server-driven
    /// `remove` / `evict_older_than` may legitimately be followed
    /// by the image being sent again.
    ///
    /// Tombstones are bounded, so a `false` here does not mean the
    /// image is coming: it only means the caller should take the
    /// slow wait-and-timeout path.
    pub fn was_evicted(&self, image_id: u64) -> bool {
        self.evicted_ids
            .lock()
            .expect("lock poisoned")
            .contains(&image_id)
    }

    /// Remove a specific image from the dictionary.
    /// Returns true if the image was present.
    pub fn remove(&self, image_id: &u64) -> bool {
        self.images.lock().expect("lock poisoned").remove(image_id)
    }

    /// Evict images with IDs below `oldest_valid`.
    /// Returns the number of entries removed.
    pub fn evict_older_than(&self, oldest_valid: u64) -> usize {
        self.images
            .lock()
            .expect("lock poisoned")
            .retain_keys(|&id| id >= oldest_valid)
    }

    /// Clear all entries.
    pub fn clear(&self) {
        self.images.lock().expect("lock poisoned").clear();
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.images.lock().expect("lock poisoned").len()
    }

    /// Whether the dictionary is empty.
    pub fn is_empty(&self) -> bool {
        self.images.lock().expect("lock poisoned").is_empty()
    }

    /// Total bytes of pixel data stored.
    pub fn total_bytes(&self) -> usize {
        self.images.lock().expect("lock poisoned").bytes()
    }

    /// Configured byte cap.
    pub fn cap_bytes(&self) -> usize {
        self.images.lock().expect("lock poisoned").cap_bytes()
    }

    /// Cumulative count of entries evicted by the byte cap since
    /// the dictionary was constructed.  Server-driven `remove` /
    /// `clear` / `evict_older_than` calls are not counted.
    pub fn evictions_total(&self) -> u64 {
        self.images.lock().expect("lock poisoned").evictions_total()
    }

    /// Record a cross-image reference that was skipped without
    /// waiting because the image being decoded had already spent its
    /// cross-reference wait budget.
    fn note_cross_ref_abandoned(&self) {
        self.cross_refs_abandoned.fetch_add(1, Ordering::Relaxed);
    }

    /// Cumulative count of cross-image references abandoned without
    /// waiting, because the image that referenced them had already
    /// spent its share of `CROSS_REF_TIMEOUT_MS`.
    ///
    /// Nothing is refused here: the reference is unsatisfied and is
    /// skipped exactly as a reference to a cap-evicted id is, it
    /// simply does not pay a second timeout to find that out.  A
    /// non-zero count means some image's GLZ stream referenced ids
    /// the dictionary did not have, which is either a server
    /// encoding against a window ryll has already dropped or a
    /// server trying to make one image hold a display channel's
    /// task.  The counter lives on the dictionary because the
    /// dictionary outlives any one decode and is shared by every
    /// display channel, which is the scope an operator reading a bug
    /// report cares about.
    pub fn cross_refs_abandoned(&self) -> u64 {
        self.cross_refs_abandoned.load(Ordering::Relaxed)
    }

    /// Cumulative bytes freed by cap-driven evictions since the
    /// dictionary was constructed.
    pub fn evicted_bytes_total(&self) -> u64 {
        self.images
            .lock()
            .expect("lock poisoned")
            .evicted_bytes_total()
    }

    /// Snapshot all image IDs (sorted) for diagnostics.
    pub fn image_ids(&self) -> Vec<u64> {
        let dict = self.images.lock().expect("lock poisoned");
        let mut ids: Vec<u64> = dict.keys().copied().collect();
        ids.sort_unstable();
        ids
    }
}

impl Default for GlzDictionary {
    fn default() -> Self {
        Self::new()
    }
}

/// Advance `out_idx` past a cross-image reference that could not be
/// satisfied, clamped to the end of the output.
///
/// Skipping the whole reference leaves the pixels it would have
/// written as zeros and keeps everything after it in place. The
/// clipping path does the opposite — a hit whose source runs short
/// advances only by what it copied, so later pixels shift — which
/// `clipped_cross_reference_leaves_next_literal_at_actual_copy_end`
/// pins as deliberate. A third case is a hit whose pixel offset lies
/// past the end of its source: it copies nothing and advances
/// nothing, the same shape as a fully clipped hit. All three are
/// lenient readings of a malformed stream, and which one is right is
/// a question about the decoder's contract rather than about these
/// two lines.
///
/// The clamp is what makes `out_idx <= output_size` an invariant of
/// the decode loop instead of a property of where its `continue`
/// statements happen to sit: `length` grows with `0xFF` continuation
/// bytes under the sender's control. The arithmetic saturates so that
/// a 32-bit target cannot wrap it either, where `length * 4` would
/// overflow at about 4 MiB of continuation bytes.
fn skip_unsatisfied_reference(out_idx: usize, length: usize, output_size: usize) -> usize {
    out_idx
        .saturating_add(length.saturating_mul(4))
        .min(output_size)
}

#[expect(
    clippy::too_many_lines,
    reason = "the GLZ format's decode loop. One pass over the compressed bytes \
     advances a read offset and an output index through literal runs, \
     same-image back-references with multi-byte extended offsets, and \
     cross-image references that may wait on the dictionary. Every \
     branch reads and writes both cursors and the output buffer, so an \
     extracted arm would take and return all three"
)]
pub async fn decompress_glz(data: &[u8], dictionary: &GlzDictionary) -> Result<DecompressedImage> {
    if data.len() < 33 {
        return Err(anyhow!("GLZ data too short for header"));
    }

    let mut cursor = Cursor::new(data);

    // Read header (big-endian!)
    let mut magic = [0u8; 4];
    cursor.read_exact(&mut magic)?;

    // Magic is stored reversed
    if magic != *GLZ_MAGIC {
        return Err(anyhow!(
            "Invalid GLZ magic: {:?} (expected {:?})",
            magic,
            GLZ_MAGIC
        ));
    }

    let version_major = cursor.read_u16::<BigEndian>()?;
    let version_minor = cursor.read_u16::<BigEndian>()?;

    if version_major != 1 {
        return Err(anyhow!(
            "Unsupported GLZ version: {}.{}",
            version_major,
            version_minor
        ));
    }

    let type_packed = cursor.read_u8()?;
    let _img_type = type_packed & 0x0F;
    let top_down = (type_packed >> 4) & 0x01 != 0;

    let width = cursor.read_u32::<BigEndian>()?;
    let height = cursor.read_u32::<BigEndian>()?;
    let _stride = cursor.read_u32::<BigEndian>()?;
    let image_id = cursor.read_u64::<BigEndian>()?;
    let win_head_dist = cursor.read_u32::<BigEndian>()?;

    tracing::debug!(
        "glz: header id={}, {}x{}, type={}, top_down={}, win_head_dist={}",
        image_id,
        width,
        height,
        _img_type,
        top_down,
        win_head_dist
    );

    // Output buffer (RGBA)
    let Some(output_size) = limits::rgba_len(width as usize, height as usize) else {
        return Err(anyhow!(
            "GLZ image dimensions refused: {}x{}",
            width,
            height
        ));
    };
    let mut output = vec![0u8; output_size];

    // Compressed data starts after the 33-byte header.
    // This implementation follows the kerbside Python reference
    // decompressor in testclient/ryll/decompressors.py.
    let mut data_offset = 33usize;
    let mut out_idx = 0usize;

    // One cross-reference wait budget for this whole image, created
    // when its first cross-image reference misses the dictionary and
    // shared by every reference after that.
    //
    // The wait exists because another display channel may be about to
    // insert the referenced image, so a miss cannot be read as a
    // permanent one. But how many references an image carries is the
    // sender's choice, and the decode is awaited inline on the display
    // channel's own task: a timeout charged per reference lets one
    // image hold that task for as many timeouts as it has references.
    // Charging the image once bounds that at a single
    // `CROSS_REF_TIMEOUT_MS` however many ids its stream names, while
    // still giving a genuinely racing insert the window it needs.
    //
    // The deadline is not reset by a reference that resolves, so a
    // peer channel that is honest but slow costs the rest of the
    // image: every reference after the budget is spent is skipped
    // without waiting, and the pixels it would have copied stay as
    // they were. That is the deliberate trade -- a bounded hold on
    // the display channel's task against some missing pixels in one
    // image -- and `glz_dictionary_cross_refs_abandoned` is how a bug
    // report tells the two causes apart.
    let mut cross_ref_deadline: Option<tokio::time::Instant> = None;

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
            // Back-reference or cross-image reference
            let mut length = (ctrl >> 5) as usize;
            let pixel_flag = (ctrl >> 4) & 0x01;
            let mut pixel_offset = (ctrl & 0x0F) as usize;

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
            // length is number of pixels to copy (minimum 2 already encoded)

            // Read the next byte -- always present, adds to pixel_offset
            if data_offset >= data.len() {
                break;
            }
            let code1 = data[data_offset];
            data_offset += 1;
            pixel_offset += (code1 as usize) << 4;

            // Read another byte for image_flag and distance/offset
            if data_offset >= data.len() {
                break;
            }
            let code2 = data[data_offset];
            data_offset += 1;
            let image_flag = ((code2 >> 6) & 0x03) as usize;

            let mut image_dist: u64;

            if pixel_flag == 0 {
                // The offset is into a previous image
                image_dist = (code2 & 0x3F) as u64;
                for i in 0..image_flag {
                    if data_offset >= data.len() {
                        break;
                    }
                    let b = data[data_offset];
                    data_offset += 1;
                    image_dist += (b as u64) << (6 + (8 * i));
                }
            } else {
                // Extended pixel offset within the same image
                let pf2 = (code2 >> 5) & 0x01;
                pixel_offset += ((code2 & 0x1F) as usize) << 12;
                image_dist = 0;
                for i in 0..image_flag {
                    if data_offset >= data.len() {
                        break;
                    }
                    let b = data[data_offset];
                    data_offset += 1;
                    image_dist += (b as u64) << (8 * i);
                }
                if pf2 != 0 {
                    if data_offset >= data.len() {
                        break;
                    }
                    let b = data[data_offset];
                    data_offset += 1;
                    pixel_offset += (b as usize) << 17;
                }
            }

            if image_dist == 0 {
                // Copy from current image (self-reference)
                pixel_offset += 1;
                // A reference before the start of the image is
                // malformed; refuse it rather than wrap: a wrapped
                // source one pixel before the start overflows the
                // `src + 4` bounds check below.
                let Some(src_start) = out_idx.checked_sub(pixel_offset * 4) else {
                    return Err(anyhow!(
                        "GLZ back-reference {} pixels before pixel {} is before the image start",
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
            } else {
                // Sharing the Arc avoids copying the whole source image for each
                // fragment. The dictionary lock is released before the pixel copy.
                let source_id = image_id.wrapping_sub(image_dist);

                // Try an immediate lookup first (common case).
                let prev_pixels = {
                    let mut dict = dictionary.images.lock().expect("lock poisoned");
                    dict.get_shared(&source_id)
                };

                let prev_pixels = match prev_pixels {
                    Some(p) => p,
                    None if dictionary.was_evicted(source_id) => {
                        // The byte cap dropped this image. It was in the
                        // dictionary once, so nothing is going to insert
                        // it during the wait — and a segment-heavy image
                        // can carry hundreds of references, each of
                        // which would otherwise cost the full
                        // CROSS_REF_TIMEOUT_MS. Treat it as an immediate
                        // miss. Logged at debug because one image can
                        // produce a great many of these; the eviction
                        // itself is logged by GlzDictionary::insert.
                        tracing::debug!(
                            "glz: cross-image ref to id {} was evicted by the dictionary \
                             cap; skipping the {}ms wait (current={}, dist={})",
                            source_id,
                            CROSS_REF_TIMEOUT_MS,
                            image_id,
                            image_dist
                        );
                        out_idx = skip_unsatisfied_reference(out_idx, length, output_size);
                        continue;
                    }
                    None => {
                        // Wait for the image to be inserted by another
                        // channel, until this image's shared deadline.
                        let deadline = *cross_ref_deadline.get_or_insert_with(|| {
                            tokio::time::Instant::now()
                                + tokio::time::Duration::from_millis(CROSS_REF_TIMEOUT_MS)
                        });
                        if deadline <= tokio::time::Instant::now() {
                            // An earlier reference in this same image
                            // already spent the budget, so this one is
                            // skipped without waiting at all. Logged at
                            // debug because one image can produce a
                            // great many of these; the first reference
                            // to miss has already warned.
                            dictionary.note_cross_ref_abandoned();
                            tracing::debug!(
                                "glz: cross-image ref to id {} abandoned without waiting; this \
                                 image has already spent its {}ms budget (current={}, dist={})",
                                source_id,
                                CROSS_REF_TIMEOUT_MS,
                                image_id,
                                image_dist
                            );
                            out_idx = skip_unsatisfied_reference(out_idx, length, output_size);
                            continue;
                        }
                        tracing::debug!(
                            "glz: cross-ref waiting: source_id={}, dict_size={}",
                            source_id,
                            dictionary.len()
                        );
                        let mut resolved = None;
                        loop {
                            let remaining =
                                deadline.saturating_duration_since(tokio::time::Instant::now());
                            if remaining.is_zero() {
                                break;
                            }
                            match tokio::time::timeout(remaining, dictionary.notify.notified())
                                .await
                            {
                                Ok(()) => {
                                    let mut dict = dictionary.images.lock().expect("lock poisoned");
                                    if let Some(pixels) = dict.get_shared(&source_id) {
                                        resolved = Some(pixels);
                                        break;
                                    }
                                    // Notification was for a different image;
                                    // loop and wait again.
                                }
                                Err(_) => break, // timeout
                            }
                        }

                        match resolved {
                            Some(p) => p,
                            None => {
                                warn_once!(
                                    "glz:cross_ref_timeout",
                                    "glz: cross-image ref to id {} not in dictionary \
                                     after {}ms timeout (current={}, dist={})",
                                    source_id,
                                    CROSS_REF_TIMEOUT_MS,
                                    image_id,
                                    image_dist
                                );
                                out_idx = skip_unsatisfied_reference(out_idx, length, output_size);
                                continue;
                            }
                        }
                    }
                };

                tracing::debug!(
                    "glz: cross-ref hit: source_id={}, pixel_offset={}, length={}, \
                     prev_img_len={}",
                    source_id,
                    pixel_offset,
                    length,
                    prev_pixels.len()
                );
                if let Some(source) = prev_pixels.get(pixel_offset * 4..) {
                    // Source and destination are separate images. Copy whole
                    // pixels in bulk, preserving clipping at either boundary.
                    let pixels = length
                        .min(source.len() / 4)
                        .min(output_size.saturating_sub(out_idx) / 4);
                    let bytes = pixels * 4;
                    if bytes > 0 {
                        output[out_idx..out_idx + bytes].copy_from_slice(&source[..bytes]);
                        out_idx += bytes;
                    }
                }
            }
        }
    }

    debug_assert!(
        out_idx <= output_size,
        "decode loop left out_idx past the end of the output: {out_idx} > {output_size}"
    );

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

    DecompressedImage::new_glz(width, height, output, image_id, win_head_dist)
        .ok_or_else(|| anyhow!("GLZ image dimensions refused: {}x{}", width, height))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A current-thread runtime with the clock paused, so a test can
    /// assert on `CROSS_REF_TIMEOUT_MS` without spending it and
    /// without a loaded runner's deschedule deciding the outcome.
    fn paused_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("current-thread runtime with a paused clock")
    }

    /// Repeated two-pixel references with changing source images and
    /// offsets exercise the same source allocations across many fragments.
    fn fragmented_cross_ref_image() -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
        let first: Vec<u8> = (0..8).flat_map(|pixel| [pixel, 31, 63, 255]).collect();
        let second: Vec<u8> = (0..8).flat_map(|pixel| [127, pixel, 191, 255]).collect();
        let mut data = Vec::new();
        data.extend_from_slice(GLZ_MAGIC);
        data.extend_from_slice(&[0, 1, 0, 1, 0x18]); // GLZ 1.1, RGB32, top down
        data.extend_from_slice(&256u32.to_be_bytes());
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(&1024u32.to_be_bytes());
        data.extend_from_slice(&9u64.to_be_bytes());
        data.extend_from_slice(&2u32.to_be_bytes());
        let mut expected = Vec::new();
        for fragment in 0..128u8 {
            let offset = (fragment % 4) * 2;
            let distance = if fragment % 2 == 0 { 2 } else { 1 };
            data.extend_from_slice(&[0x40 | offset, 0, distance]);
            let source = if distance == 2 { &first } else { &second };
            let start = usize::from(offset) * 4;
            expected.extend_from_slice(&source[start..start + 8]);
        }
        (data, first, second, expected)
    }

    #[test]
    fn fragmented_cross_references_decode_exact_pixels() {
        let (data, first, second, expected) = fragmented_cross_ref_image();
        let dict = GlzDictionary::with_cap(1024);
        dict.insert(7, first);
        dict.insert(8, second);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let image = rt.block_on(decompress_glz(&data, &dict)).unwrap();

        assert_eq!(image.pixels, expected);
        assert_eq!((image.width, image.height), (256, 1));
        assert_eq!(dict.total_bytes(), 64);
        assert_eq!(dict.image_ids(), vec![7, 8]);
    }

    #[test]
    fn waiting_cross_reference_decodes_after_source_insertion() {
        use std::future::{poll_fn, Future};
        use std::task::Poll;

        let (data, first, second, expected) = fragmented_cross_ref_image();
        let dict = GlzDictionary::with_cap(1024);
        dict.insert(8, second);
        // Paused: the 100 ms safety-net timer must not be left running
        // behind a test whose ordering is already deterministic.
        let rt = paused_runtime();
        rt.block_on(async {
            let mut decode = Box::pin(decompress_glz(&data, &dict));
            // Poll once to register the missing-image notification. This
            // guarantees the wait path is exercised without timing sleeps.
            poll_fn(|cx| {
                assert!(decode.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            dict.insert(7, first);
            assert_eq!(decode.await.unwrap().pixels, expected);
        });
    }

    #[test]
    fn shared_source_survives_dictionary_window_invalidation() {
        use std::sync::Arc;

        let dict = GlzDictionary::with_cap(1024);
        dict.insert(7, vec![19; 256]);
        dict.insert(8, vec![29; 256]);
        let source = dict.images.lock().unwrap().get_shared(&7).unwrap();
        let lifetime = Arc::downgrade(&source);

        assert_eq!(dict.evict_older_than(8), 1);
        assert_eq!(dict.total_bytes(), 256);
        assert_eq!(dict.image_ids(), vec![8]);
        assert!(!dict.was_evicted(7));
        assert_eq!(dict.evictions_total(), 0);
        assert_eq!(&**source, &[19; 256]);
        drop(source);
        assert!(lifetime.upgrade().is_none());
    }

    fn glz_rgb32_row(width: u32, payload: &[u8]) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(GLZ_MAGIC);
        data.extend_from_slice(&[0, 1, 0, 1, 0x18]); // GLZ 1.1, top-down RGB32
        for value in [width, 1, width * 4] {
            data.extend_from_slice(&value.to_be_bytes());
        }
        data.extend_from_slice(&1u64.to_be_bytes());
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(payload);
        data
    }

    #[test]
    fn cross_reference_copies_only_complete_pixels_within_both_buffers() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        for source_len in 1..=19u8 {
            let source: Vec<u8> = (1..=source_len).collect();
            let dict = GlzDictionary::with_cap(1024);
            dict.insert(0, source.clone());
            for width in 1..=5u32 {
                for offset in 0..=5u8 {
                    for length in 2..=6u8 {
                        let payload = [(length << 5) | offset, 0, 1];
                        let data = glz_rgb32_row(width, &payload);
                        let image = rt.block_on(decompress_glz(&data, &dict)).unwrap();
                        let mut expected: Vec<u8> = source
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .skip(usize::from(offset))
                            .take(usize::from(length))
                            .take(width as usize)
                            .flatten()
                            .copied()
                            .collect();
                        expected.resize(width as usize * 4, 0);
                        assert_eq!(
                            image.pixels, expected,
                            "source_len={source_len}, width={width}, offset={offset}, length={length}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn clipped_cross_reference_leaves_next_literal_at_actual_copy_end() {
        let dict = GlzDictionary::with_cap(1024);
        dict.insert(0, vec![1, 2, 3, 4, 5, 6, 7, 8, 0xaa, 0xbb]);
        let rt = tokio::runtime::Runtime::new().unwrap();
        for (reference, mut expected) in [
            (vec![0x81, 0, 1], vec![5, 6, 7, 8]), // One complete pixel remains.
            (vec![0x82, 0, 1], vec![]),           // Only an incomplete pixel remains.
            (vec![0x8f, 0, 1], vec![]),           // Offset beyond the source.
            (vec![0x5f, 0xff, 0x7f, 1, 0xff], vec![]), // Maximum extended offset.
        ] {
            let mut payload = reference.clone();
            payload.extend_from_slice(&[0, 9, 10, 11]); // One literal BGR pixel.
            expected.extend_from_slice(&[11, 10, 9, 255]);
            expected.resize(12, 0);
            let data = glz_rgb32_row(3, &payload);
            let image = rt.block_on(decompress_glz(&data, &dict)).unwrap();
            assert_eq!(image.pixels, expected, "reference={reference:?}");
        }
    }

    #[test]
    fn self_reference_expands_overlapping_pixel_pattern() {
        let data = glz_rgb32_row(8, &[1, 1, 2, 3, 4, 5, 6, 0xc1, 0, 0]);
        let dict = GlzDictionary::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let image = rt.block_on(decompress_glz(&data, &dict)).unwrap();
        // Two literal pixels followed by six pixels at distance two. Later
        // pixels in the reference read pixels written earlier in the same run.
        assert_eq!(image.pixels, [3, 2, 1, 255, 6, 5, 4, 255].repeat(4));
    }

    #[test]
    fn glz_absurd_dimensions_refused_before_allocation() {
        let mut data = Vec::new();
        data.extend_from_slice(GLZ_MAGIC);
        data.extend_from_slice(&[0, 1]); // Version major
        data.extend_from_slice(&[0, 0]); // Version minor
        data.push(0x10); // Type packed, top down
        data.extend_from_slice(&65535u32.to_be_bytes()); // Width
        data.extend_from_slice(&65535u32.to_be_bytes()); // Height
        data.extend_from_slice(&0u32.to_be_bytes()); // Stride
        data.extend_from_slice(&1u64.to_be_bytes()); // Image ID
        data.extend_from_slice(&0u32.to_be_bytes()); // Win head dist
        data.extend_from_slice(&[0, 1, 2, 3]); // Tiny payload

        let dict = GlzDictionary::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt
            .block_on(decompress_glz(&data, &dict))
            .expect_err("absurd dimensions must be refused");
        assert!(err.to_string().contains("65535x65535"), "{}", err);
    }

    /// A 2x1 top-down GLZ image: one literal pixel, then `refs`.
    fn glz_image_2x1(refs: &[u8]) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(GLZ_MAGIC);
        data.extend_from_slice(&[0, 1]); // Version major
        data.extend_from_slice(&[0, 0]); // Version minor
        data.push(0x10); // Type packed, top down
        data.extend_from_slice(&2u32.to_be_bytes()); // Width
        data.extend_from_slice(&1u32.to_be_bytes()); // Height
        data.extend_from_slice(&8u32.to_be_bytes()); // Stride
        data.extend_from_slice(&1u64.to_be_bytes()); // Image ID
        data.extend_from_slice(&0u32.to_be_bytes()); // Win head dist
        data.extend_from_slice(&[0x00, 10, 20, 30]); // One literal BGR pixel
        data.extend_from_slice(refs);
        data
    }

    #[test]
    fn glz_back_reference_before_image_start_is_refused() {
        // ctrl 0x21: a one-pixel self-reference (pixel flag and image
        // distance both zero) whose distance is 2 pixels from pixel 1,
        // one before the start. This used to panic on an overflowing
        // bounds check.
        let dict = GlzDictionary::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt
            .block_on(decompress_glz(&glz_image_2x1(&[0x21, 0x00, 0x00]), &dict))
            .expect_err("a reference before the image start must be refused");
        assert!(
            err.to_string().contains("before the image start"),
            "{}",
            err
        );
    }

    #[test]
    fn glz_back_reference_to_previous_pixel_still_decodes() {
        // ctrl 0x20: the same reference at a distance of one pixel,
        // which repeats the literal. The refusal above must not catch
        // this legitimate reference.
        let dict = GlzDictionary::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let img = rt
            .block_on(decompress_glz(&glz_image_2x1(&[0x20, 0x00, 0x00]), &dict))
            .expect("valid reference");
        assert_eq!(img.pixels, vec![30, 20, 10, 255, 30, 20, 10, 255]);
    }

    #[test]
    fn test_glz_header_parse() {
        // Minimal GLZ header (33 bytes)
        let mut header = Vec::new();
        header.extend_from_slice(GLZ_MAGIC); // Magic
        header.extend_from_slice(&[0, 1]); // Version major
        header.extend_from_slice(&[0, 0]); // Version minor
        header.push(0); // Type packed
        header.extend_from_slice(&[0, 0, 0, 2]); // Width = 2
        header.extend_from_slice(&[0, 0, 0, 2]); // Height = 2
        header.extend_from_slice(&[0, 0, 0, 8]); // Stride = 8
        header.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]); // Image ID = 1
        header.extend_from_slice(&[0, 0, 0, 0]); // Win head dist = 0

        // Add some literal pixels (ctrl=3 means 4 pixels)
        header.push(3);
        // 4 BGR triplets
        for _ in 0..4 {
            header.extend_from_slice(&[0, 128, 255]); // BGR
        }

        let dict = GlzDictionary::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(decompress_glz(&header, &dict));
        assert!(result.is_ok());

        let img = result.unwrap();
        assert_eq!(img.width, 2);
        assert_eq!(img.height, 2);
        assert_eq!(img.pixels.len(), 16); // 2x2x4 RGBA
    }

    #[test]
    fn dict_insert_under_cap_no_eviction() {
        let dict = GlzDictionary::with_cap(1024);
        dict.insert(1, vec![0u8; 256]);
        dict.insert(2, vec![0u8; 256]);
        assert_eq!(dict.len(), 2);
        assert_eq!(dict.total_bytes(), 512);
        assert_eq!(dict.evictions_total(), 0);
        assert_eq!(dict.evicted_bytes_total(), 0);
    }

    #[test]
    fn dict_insert_over_cap_evicts_oldest() {
        // An explicit entry cap: this test is about the byte cap, and
        // the entry cap derived from 300 bytes would evict first.
        let dict = GlzDictionary::with_caps(300, 8);
        dict.insert(1, vec![0u8; 100]);
        dict.insert(2, vec![0u8; 100]);
        dict.insert(3, vec![0u8; 100]);
        assert_eq!(dict.total_bytes(), 300);
        assert_eq!(dict.evictions_total(), 0);

        // Push past the cap — key=1 (LRU) must go.
        dict.insert(4, vec![0u8; 100]);
        assert_eq!(dict.len(), 3);
        assert_eq!(dict.total_bytes(), 300);
        assert_eq!(dict.evictions_total(), 1);
        assert_eq!(dict.evicted_bytes_total(), 100);

        let ids = dict.image_ids();
        assert_eq!(ids, vec![2, 3, 4]);
    }

    #[test]
    fn dict_remove_does_not_count_as_eviction() {
        let dict = GlzDictionary::with_cap(1024);
        dict.insert(1, vec![0u8; 100]);
        dict.insert(2, vec![0u8; 100]);
        assert!(dict.remove(&1));
        assert_eq!(dict.len(), 1);
        assert_eq!(dict.total_bytes(), 100);
        assert_eq!(dict.evictions_total(), 0);
    }

    #[test]
    fn dict_evict_older_than_does_not_count_as_eviction() {
        let dict = GlzDictionary::with_cap(1024);
        dict.insert(1, vec![0u8; 100]);
        dict.insert(2, vec![0u8; 100]);
        dict.insert(3, vec![0u8; 100]);
        let removed = dict.evict_older_than(2);
        assert_eq!(removed, 1);
        assert_eq!(dict.len(), 2);
        assert_eq!(dict.evictions_total(), 0);
    }

    #[test]
    fn dict_cap_bytes_surface() {
        let dict = GlzDictionary::with_cap(123_456);
        assert_eq!(dict.cap_bytes(), 123_456);
    }

    #[test]
    fn dict_tombstones_cap_evicted_ids_only() {
        // As in dict_insert_over_cap_evicts_oldest: the eviction under
        // test is a byte-cap one, so the entry cap is set explicitly.
        let dict = GlzDictionary::with_caps(300, 8);
        dict.insert(1, vec![0u8; 100]);
        dict.insert(2, vec![0u8; 100]);
        dict.insert(3, vec![0u8; 100]);
        assert!(!dict.was_evicted(1));

        // Pushes past the cap: id 1 (LRU) is evicted.
        dict.insert(4, vec![0u8; 100]);
        assert!(dict.was_evicted(1), "cap-evicted id should be tombstoned");
        assert!(!dict.was_evicted(2), "live id must not be tombstoned");

        // Server-driven removal is not an eviction: the server may
        // simply send the image again.
        assert!(dict.remove(&2));
        assert!(!dict.was_evicted(2));

        // Re-inserting a tombstoned id clears its tombstone.
        dict.insert(1, vec![0u8; 100]);
        assert!(
            !dict.was_evicted(1),
            "re-inserted id must not stay tombstoned"
        );
    }

    /// Build a GLZ image whose single segment is a cross-frame
    /// reference to `image_id - 1`.
    ///
    /// Byte layout after the 33-byte header:
    ///   ctrl  0x40 — length bits 2, pixel_flag 0 (previous image),
    ///                pixel_offset low nibble 0
    ///   code1 0x00 — no additional pixel offset
    ///   code2 0x01 — image_flag 0, image_dist 1
    fn glz_cross_ref_image(image_id: u64) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(GLZ_MAGIC);
        data.extend_from_slice(&[0, 1]); // version major
        data.extend_from_slice(&[0, 0]); // version minor
        data.push(0x10); // type packed, top_down set
        data.extend_from_slice(&2u32.to_be_bytes()); // width
        data.extend_from_slice(&2u32.to_be_bytes()); // height
        data.extend_from_slice(&8u32.to_be_bytes()); // stride
        data.extend_from_slice(&image_id.to_be_bytes());
        data.extend_from_slice(&0u32.to_be_bytes()); // win_head_dist
        data.extend_from_slice(&[0x40, 0x00, 0x01]);
        data
    }

    #[test]
    fn cross_ref_to_evicted_id_does_not_wait() {
        let dict = GlzDictionary::with_caps(200, 8);
        // Insert id 4, then push it out with two more images so the
        // cap evicts it and leaves a tombstone.
        dict.insert(4, vec![0u8; 100]);
        dict.insert(5, vec![0u8; 100]);
        dict.insert(6, vec![0u8; 100]);
        assert!(dict.was_evicted(4), "test setup: id 4 should be evicted");

        let data = glz_cross_ref_image(5);
        let rt = paused_runtime();
        let (result, elapsed) = rt.block_on(async {
            let start = tokio::time::Instant::now();
            let result = decompress_glz(&data, &dict).await;
            (result, start.elapsed())
        });

        assert!(result.is_ok(), "decode should still succeed: {result:?}");
        // On a paused clock the fast path is exact rather than
        // approximate: it awaits no timer at all.
        assert_eq!(
            elapsed,
            Duration::ZERO,
            "a reference to an evicted id must not wait"
        );
        assert_eq!(
            dict.cross_refs_abandoned(),
            0,
            "a tombstoned reference is not an abandoned one: the budget never came into it"
        );
    }

    #[test]
    fn many_cross_refs_to_an_unknown_id_cost_one_timeout_for_the_image() {
        // The whole point of the per-image budget. Every one of these
        // references names an id the dictionary has never held, so
        // none of them can take the tombstone fast path; charged per
        // reference they would cost `refs` timeouts on the display
        // channel's own task.
        let refs = 100usize;
        let dict = GlzDictionary::with_cap(1024);
        let payload = [0x40, 0x00, 0x01].repeat(refs);
        let data = glz_rgb32_row(refs as u32 * 2, &payload);
        let rt = paused_runtime();
        let (image, elapsed) = rt.block_on(async {
            let start = tokio::time::Instant::now();
            let image = decompress_glz(&data, &dict).await.unwrap();
            (image, start.elapsed())
        });

        assert_eq!(
            elapsed,
            Duration::from_millis(CROSS_REF_TIMEOUT_MS),
            "{refs} unsatisfied references must cost one timeout between them, not one each"
        );
        assert_eq!(
            dict.cross_refs_abandoned(),
            refs as u64 - 1,
            "the first reference waits out the budget; every later one is abandoned"
        );
        // Each skipped reference leaves its pixels as zeros and
        // advances past them, so the decode still produces a
        // full-sized image.
        assert_eq!(image.pixels, vec![0u8; refs * 8]);
    }

    #[test]
    fn repeated_self_reference_distance_never_reaches_the_cross_reference_wait() {
        // An `image_dist` of zero is a back-reference into the image
        // being decoded, not a cross-image reference, so it is served
        // from the output buffer and never touches the dictionary or
        // the budget however many times it appears. This pins that:
        // the distance that would name the image itself cannot be
        // used to buy a wait.
        let refs = 100usize;
        let dict = GlzDictionary::with_cap(1024);
        let mut payload = vec![0x00, 10, 20, 30]; // One literal BGR pixel.
        payload.extend_from_slice(&[0x40, 0x00, 0x00].repeat(refs));
        let data = glz_rgb32_row(refs as u32 * 2 + 1, &payload);
        let rt = paused_runtime();
        let (image, elapsed) = rt.block_on(async {
            let start = tokio::time::Instant::now();
            let image = decompress_glz(&data, &dict).await.unwrap();
            (image, start.elapsed())
        });

        assert_eq!(
            elapsed,
            Duration::ZERO,
            "a zero distance is a back-reference and must await nothing"
        );
        assert_eq!(dict.cross_refs_abandoned(), 0);
        assert_eq!(image.pixels, [30, 20, 10, 255].repeat(refs * 2 + 1));
    }

    #[test]
    fn a_tombstoned_reference_does_not_spend_the_image_wait_budget() {
        // The budget opens on the first reference that actually waits,
        // not on the first one that misses: a tombstoned id is skipped
        // for free, so an unknown id later in the same image still
        // gets its window for a racing insert from another channel.
        let dict = GlzDictionary::with_caps(200, 8);
        dict.insert(0, vec![0u8; 100]);
        dict.insert(1, vec![0u8; 100]);
        dict.insert(2, vec![0u8; 100]);
        assert!(dict.was_evicted(0), "test setup: id 0 must be tombstoned");

        // Image id 1: distance 1 names tombstoned id 0, distance 5
        // names an id the dictionary has never held.
        let data = glz_rgb32_row(4, &[0x40, 0x00, 0x01, 0x40, 0x00, 0x05]);
        let rt = paused_runtime();
        let (image, elapsed) = rt.block_on(async {
            let start = tokio::time::Instant::now();
            let image = decompress_glz(&data, &dict).await.unwrap();
            (image, start.elapsed())
        });

        assert_eq!(
            elapsed,
            Duration::from_millis(CROSS_REF_TIMEOUT_MS),
            "the unknown id must still get the full window"
        );
        assert_eq!(dict.cross_refs_abandoned(), 0);
        assert_eq!(image.pixels, vec![0u8; 16]);
    }

    #[test]
    fn concurrent_insert_resolves_after_an_earlier_image_spent_its_budget() {
        use std::sync::Arc;

        // The property the wait exists for, and the one a budget held
        // anywhere other than per decode would break: the first image
        // spends the whole budget on an id nothing inserts, and the
        // second image's reference is still satisfied by another
        // task's insert part-way through its own window.
        let dict = Arc::new(GlzDictionary::with_cap(1024));
        let rt = paused_runtime();
        rt.block_on(async {
            let first = glz_rgb32_row(2, &[0x40, 0x00, 0x01]);
            let start = tokio::time::Instant::now();
            decompress_glz(&first, &dict).await.unwrap();
            assert_eq!(
                start.elapsed(),
                Duration::from_millis(CROSS_REF_TIMEOUT_MS),
                "test setup: the first image must spend a whole budget"
            );

            let source: Vec<u8> = (1..=8u8).collect();
            let inserter = tokio::spawn({
                let dict = Arc::clone(&dict);
                let source = source.clone();
                async move {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    dict.insert(0, source);
                }
            });

            let second = glz_rgb32_row(2, &[0x40, 0x00, 0x01]);
            let start = tokio::time::Instant::now();
            let image = decompress_glz(&second, &dict).await.unwrap();
            inserter.await.unwrap();

            assert_eq!(
                start.elapsed(),
                Duration::from_millis(10),
                "the second image must wait for the insert, not inherit a spent budget"
            );
            assert_eq!(
                image.pixels, source,
                "the racing insert must satisfy the reference"
            );
            assert_eq!(dict.cross_refs_abandoned(), 0);
        });
    }

    #[test]
    fn cross_ref_to_unknown_id_still_waits() {
        // The counterpart to the test above: an id the dictionary has
        // never held might still arrive from another channel, so the
        // wait is kept. This is what makes the fast path above a
        // meaningful assertion rather than a tautology.
        let dict = GlzDictionary::with_cap(1024);
        assert!(!dict.was_evicted(4));

        let data = glz_cross_ref_image(5);
        let rt = paused_runtime();
        let (result, elapsed) = rt.block_on(async {
            let start = tokio::time::Instant::now();
            let result = decompress_glz(&data, &dict).await;
            (result, start.elapsed())
        });

        assert!(result.is_ok(), "decode should still succeed: {result:?}");
        assert_eq!(
            elapsed,
            Duration::from_millis(CROSS_REF_TIMEOUT_MS),
            "an unknown id should wait out the whole timeout"
        );
    }

    /// The clamp itself, independent of the decode loop: the two
    /// end-to-end skip tests below decode to the same pixels with or
    /// without it, and the `debug_assert!` that does notice is compiled
    /// out of a build without debug assertions.
    #[test]
    fn skip_unsatisfied_reference_stops_at_the_end_of_the_output() {
        // Within the output: advances by the whole reference.
        assert_eq!(skip_unsatisfied_reference(0, 1, 8), 4);
        assert_eq!(skip_unsatisfied_reference(4, 1, 8), 8);
        // The skip fixtures' shape: 1022 pixels against two.
        assert_eq!(skip_unsatisfied_reference(0, 1022, 8), 8);
        // Already at the end stays there.
        assert_eq!(skip_unsatisfied_reference(8, 1, 8), 8);
    }

    #[test]
    fn skip_unsatisfied_reference_saturates_instead_of_wrapping() {
        // The addition would wrap past usize::MAX: MAX - 4 + 8. (With
        // a length of 1 it would land exactly on MAX and prove
        // nothing.)
        assert_eq!(skip_unsatisfied_reference(usize::MAX - 4, 2, 8), 8);
        // The multiplication would wrap: `length * 4` overflows.
        assert_eq!(skip_unsatisfied_reference(0, usize::MAX, 8), 8);
        assert_eq!(skip_unsatisfied_reference(0, usize::MAX / 4 + 1, 8), 8);
    }

    #[test]
    fn evicted_cross_reference_longer_than_the_output_is_skipped_whole() {
        let dict = GlzDictionary::with_caps(200, 8);
        dict.insert(0, vec![7u8; 100]);
        dict.insert(1, vec![8u8; 100]);
        dict.insert(2, vec![9u8; 100]);
        assert!(dict.was_evicted(0), "test setup: id 0 must be tombstoned");

        // ctrl 0xE0 asks for the extended length form; three 0xFF
        // continuations and a 250 make it 1022 pixels, against an
        // output of two. Then code1 0, image_dist 1 (so source id 0,
        // the tombstoned one), then one literal pixel. The skip fills
        // the output, so the literal is never decoded; it is there so
        // that a skip which failed to advance `out_idx` would decode
        // it at pixel 0 and fail the assertion below.
        let payload = [0xE0, 0xFF, 0xFF, 0xFF, 250, 0x00, 0x01, 0x00, 9, 10, 11];
        let data = glz_rgb32_row(2, &payload);
        let rt = paused_runtime();
        let image = rt.block_on(decompress_glz(&data, &dict)).unwrap();

        // This catches a skip that does not advance. It does not, on
        // its own, catch one that advances unclamped: the output is
        // the same either way, and only the `debug_assert!` on
        // `out_idx` at the end of the decode loop notices, so in a
        // build without debug assertions it passes regardless. The
        // clamp's regression guard is
        // `skip_unsatisfied_reference_stops_at_the_end_of_the_output`.
        assert_eq!(image.pixels, vec![0u8; 8]);
    }

    #[test]
    fn timed_out_cross_reference_longer_than_the_output_is_skipped_whole() {
        // The counterpart of the test above on the other miss path:
        // there the source was tombstoned and the skip is immediate,
        // here it is an id the dictionary has never held, so the skip
        // happens after the timeout. Both advance `out_idx` past a
        // reference the sender sized far beyond the output, and both
        // have to leave it no further than the end. The same caveat
        // applies: this catches a skip that does not advance, and only
        // a debug-assertions build catches an unclamped one here.
        let dict = GlzDictionary::with_cap(1024);
        assert!(!dict.was_evicted(0), "test setup: id 0 is simply unknown");

        let payload = [0xE0, 0xFF, 0xFF, 0xFF, 250, 0x00, 0x01, 0x00, 9, 10, 11];
        let data = glz_rgb32_row(2, &payload);
        let rt = paused_runtime();
        let (image, elapsed) = rt.block_on(async {
            let start = tokio::time::Instant::now();
            let image = decompress_glz(&data, &dict).await.unwrap();
            (image, start.elapsed())
        });

        assert_eq!(elapsed, Duration::from_millis(CROSS_REF_TIMEOUT_MS));
        assert_eq!(image.pixels, vec![0u8; 8]);
    }

    #[test]
    fn cross_reference_to_a_cleared_id_waits_instead_of_short_circuiting() {
        // `clear` is server-driven invalidation, not a cap eviction, so
        // it leaves no tombstone: the id may still arrive from another
        // display channel, and the decode has to wait for it rather
        // than take the evicted-id fast path.
        let dict = GlzDictionary::with_cap(1024);
        dict.insert(0, vec![5u8; 8]);
        dict.clear();
        assert!(!dict.was_evicted(0), "clear must not tombstone an id");

        let data = glz_rgb32_row(2, &[0x40, 0x00, 0x01]);
        let rt = paused_runtime();
        let (image, elapsed) = rt.block_on(async {
            let start = tokio::time::Instant::now();
            let image = decompress_glz(&data, &dict).await.unwrap();
            (image, start.elapsed())
        });

        assert_eq!(
            elapsed,
            Duration::from_millis(CROSS_REF_TIMEOUT_MS),
            "a cleared id must take the wait path, not the tombstone path"
        );
        assert_eq!(image.pixels, vec![0u8; 8]);
    }
}
