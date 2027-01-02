//! The draw opcodes: decode, resolve the source image, and emit.

use anyhow::{Context, Result};
use tracing::debug;

use super::draw_decode::{
    decode_copy_bits, decode_draw_alpha_blend, decode_draw_blend, decode_draw_fill,
    decode_draw_opaque, decode_draw_solid_fill, decode_draw_transparent, is_kept_for_later,
    AlphaBlend, BlendOutcome, CopyBitsOutcome, FillOutcome, OpaqueOutcome, SolidFillOutcome,
    TransparentOutcome,
};
use super::images::CompositeMode;
use super::{event_clip, ltrb, DisplayChannel};
use crate::channels::ChannelEvent;
use crate::LogConfig;
use shakenfist_spice_protocol::logging;
use shakenfist_spice_protocol::messages::{DrawBase, ImageDescriptor, Rect, SpiceCopy, WireType};
use shakenfist_spice_protocol::reader::{BoundedReader, LinkError};
use shakenfist_spice_protocol::warn_once;

/// Emit a one-line "surface / rect / clip_type" preview of a draw-op
/// payload when `-v` verbose mode is set. Handlers call this as a
/// cheap header on entry; the real decoding still happens in the
/// `decode_*` classifier. Doing it here keeps the nine image- and
/// mask-bearing handlers from each copy-pasting the same eight
/// lines.
fn log_draw_base_if_verbose(log_config: LogConfig, payload: &[u8], op_name: &str) {
    if !log_config.verbose {
        return;
    }
    if let Ok(base) = DrawBase::decode(payload) {
        let (left, top, right, bottom) = ltrb(&base.bbox);
        logging::log_detail(&format!(
            "{}: surface={}, rect=({},{})-({},{}), clip_type={}",
            op_name, base.surface_id, left, top, right, bottom, base.clip.clip_type,
        ));
    }
}

/// Warn, once per draw op, that its source image pointer is null.
fn warn_null_src_bitmap(op_name: &str) {
    logging::warn_once_impl(
        logging::intern_key(format!(
            "display:decode_failure:{}:null_src_bitmap",
            op_name
        )),
        &format!("display: {}: null src_bitmap", op_name),
    );
}

/// Warn, once per draw op, that its source image has no room for a
/// descriptor: `have` bytes are available to an image at `offset`.
fn warn_short_img_desc(op_name: &str, have: usize, offset: usize) {
    logging::warn_once_impl(
        logging::intern_key(format!(
            "display:decode_failure:{}:short_payload_img_desc",
            op_name
        )),
        &format!(
            "display: {}: payload too short for image descriptor \
             (have {}, need {}, offset={})",
            op_name,
            have,
            offset + ImageDescriptor::SIZE,
            offset
        ),
    );
}

impl DisplayChannel {
    pub(super) async fn handle_draw_copy(&mut self, payload: &[u8]) -> Result<()> {
        if payload.len() < DrawBase::MIN_SIZE {
            warn_once!(
                "display:decode_failure:draw_copy:short_payload",
                "display: draw_copy payload too short"
            );
            return Ok(());
        }

        // A DrawBase whose clip rectangles are cut short ends the channel,
        // as every DrawBase failure does.
        let mut r = BoundedReader::new(payload);
        let base = DrawBase::read(&mut r).context("malformed DRAW_COPY base")?;

        if self.log_config.verbose {
            let (left, top, right, bottom) = ltrb(&base.bbox);
            logging::log_detail(&format!(
                "surface={}, rect=({},{}) to ({},{}), clip_type={}",
                base.surface_id, left, top, right, bottom, base.clip.clip_type
            ));
        }

        // The SpiceCopy follows: a src_bitmap offset pointing to the
        // SpiceImage, then the rest of its 36 bytes. A body too short for
        // the offset and one too short for the rest warn separately.
        let short_of_offset = r.remaining() < 4;
        let Ok(copy) = SpiceCopy::read(&mut r) else {
            if short_of_offset {
                warn_once!(
                    "display:decode_failure:draw_copy:short_spice_copy",
                    "display: draw_copy: payload too short for SpiceCopy"
                );
            } else {
                warn_once!(
                    "display:decode_failure:draw_copy:short_spice_copy_header",
                    "display: draw_copy: payload too short for SpiceCopy header"
                );
            }
            return Ok(());
        };

        if self.log_config.verbose {
            debug!(
                "display: draw_copy detail: rop={:#x}, scale={}, mask={:#x}, \
                 pos=({},{}), mask_bmp={}, clip_type={}, clip_rects={}",
                copy.rop_descriptor,
                copy.scale_mode,
                copy.mask.flags,
                copy.mask.pos.x,
                copy.mask.pos.y,
                copy.mask.bitmap_offset,
                base.clip.clip_type,
                base.clip.rects.len()
            );
        }

        self.decode_copy_image_and_emit(payload, "draw_copy", &base, &copy, r.position())
            .await
    }

    /// Decode and draw the source image of a DRAW_COPY or DRAW_BLEND,
    /// found through the protocol crate's pointer resolution.
    ///
    /// The image's bytes run to the mask image, if it comes next, or to
    /// the end of the payload. A pointer into the draw's fixed fields is
    /// refused.
    async fn decode_copy_image_and_emit(
        &mut self,
        payload: &[u8],
        op_name: &str,
        base: &DrawBase,
        copy: &SpiceCopy,
        fixed_len: usize,
    ) -> Result<()> {
        let src_bitmap_offset = copy.src_bitmap as usize;
        let mut image = match copy.src_bitmap_reader(payload, fixed_len) {
            Ok(Some(image)) => image,
            Ok(None) => {
                warn_null_src_bitmap(op_name);
                return Ok(());
            }
            Err(LinkError::PointerIntoFixedPart { .. }) => {
                logging::warn_once_impl(
                    logging::intern_key(format!(
                        "display:decode_failure:{}:src_bitmap_in_fixed_part",
                        op_name
                    )),
                    &format!(
                        "display: {}: src_bitmap {} points into the first {} bytes, \
                         which are fixed fields",
                        op_name, src_bitmap_offset, fixed_len
                    ),
                );
                return Ok(());
            }
            Err(_) => {
                warn_short_img_desc(op_name, payload.len(), src_bitmap_offset);
                return Ok(());
            }
        };
        let available = image.remaining();
        let Ok(img_desc) = ImageDescriptor::read(&mut image) else {
            warn_short_img_desc(op_name, src_bitmap_offset + available, src_bitmap_offset);
            return Ok(());
        };
        let image_data = image.read_bytes(image.remaining())?;

        self.decode_image_and_emit(
            op_name,
            base,
            &img_desc,
            image_data,
            &copy.src_area,
            CompositeMode::Overwrite,
        )
        .await
    }

    /// Decode and draw the source image of a DRAW_OPAQUE,
    /// DRAW_TRANSPARENT or DRAW_ALPHA_BLEND, at an offset into the
    /// payload. Its bytes run to the end of the payload.
    #[allow(clippy::too_many_arguments)]
    async fn decode_image_at_offset_and_emit(
        &mut self,
        payload: &[u8],
        op_name: &str,
        base: &DrawBase,
        src_bitmap_offset: usize,
        src_top: u32,
        src_left: u32,
        src_bottom: u32,
        src_right: u32,
        composite: CompositeMode,
    ) -> Result<()> {
        if src_bitmap_offset == 0 {
            warn_null_src_bitmap(op_name);
            return Ok(());
        }

        let image_start = src_bitmap_offset;
        if payload.len() < image_start + ImageDescriptor::SIZE {
            warn_short_img_desc(op_name, payload.len(), src_bitmap_offset);
            return Ok(());
        }

        let img_desc = ImageDescriptor::decode(&payload[image_start..])?;
        let paints_nothing = matches!(composite, CompositeMode::AlphaBlend { alpha: 0 });
        if paints_nothing && !is_kept_for_later(&img_desc) {
            return Ok(());
        }
        let image_data = &payload[image_start + ImageDescriptor::SIZE..];
        // The source rect as spice.proto's signed Rect, with the same
        // bits.
        let src_area = Rect {
            top: src_top as i32,
            left: src_left as i32,
            bottom: src_bottom as i32,
            right: src_right as i32,
        };
        self.decode_image_and_emit(op_name, base, &img_desc, image_data, &src_area, composite)
            .await
    }

    pub(super) async fn handle_draw_fill(&mut self, payload: &[u8]) -> Result<()> {
        log_draw_base_if_verbose(self.log_config, payload, "draw_fill");
        let outcome = decode_draw_fill(payload)?;
        match outcome {
            FillOutcome::SkipNonOpPut { rop } => {
                warn_once!(
                    "display:draw_fill:non_op_put",
                    "display: draw_fill: unhandled ROP descriptor {:#x}, skipping",
                    rop
                );
            }
            FillOutcome::SkipNoneBrush => {
                warn_once!(
                    "display:draw_fill:none_brush",
                    "display: draw_fill: NONE brush, skipping"
                );
            }
            FillOutcome::SkipPatternBrush => {
                warn_once!(
                    "display:draw_fill:pattern_brush",
                    "display: draw_fill: PATTERN brush not yet supported, skipping"
                );
            }
            FillOutcome::Paint {
                base,
                colour,
                masked_fallback,
            } => {
                if masked_fallback {
                    warn_once!(
                        "display:draw_fill:mask_present",
                        "display: draw_fill: non-null mask, painting unmasked"
                    );
                }
                let rect = ltrb(&base.bbox);
                let Some(clip) = event_clip(&base, rect, "draw_fill") else {
                    return Ok(());
                };
                self.events
                    .emit(ChannelEvent::FillRect {
                        display_channel_id: self.channel_id,
                        surface_id: base.surface_id,
                        rect,
                        colour,
                        clip,
                        produced_at_secs: self.traffic.elapsed().as_secs_f64(),
                    })
                    .await;
            }
        }

        Ok(())
    }

    async fn handle_draw_solid_fill(
        &mut self,
        payload: &[u8],
        op_name: &'static str,
        mask_warn_key: &'static str,
        colour: [u8; 4],
    ) -> Result<()> {
        log_draw_base_if_verbose(self.log_config, payload, op_name);
        let SolidFillOutcome::Paint {
            base,
            masked_fallback,
        } = decode_draw_solid_fill(payload)?;

        if masked_fallback {
            logging::warn_once_impl(
                mask_warn_key,
                &format!("display: {}: non-null mask, painting unmasked", op_name),
            );
        }

        let rect = ltrb(&base.bbox);
        let Some(clip) = event_clip(&base, rect, op_name) else {
            return Ok(());
        };
        self.events
            .emit(ChannelEvent::FillRect {
                display_channel_id: self.channel_id,
                surface_id: base.surface_id,
                rect,
                colour,
                clip,
                produced_at_secs: self.traffic.elapsed().as_secs_f64(),
            })
            .await;

        Ok(())
    }

    pub(super) async fn handle_draw_blackness(&mut self, payload: &[u8]) -> Result<()> {
        self.handle_draw_solid_fill(
            payload,
            "draw_blackness",
            "display:draw_blackness:mask_present",
            [0, 0, 0, 0xff],
        )
        .await
    }

    pub(super) async fn handle_draw_whiteness(&mut self, payload: &[u8]) -> Result<()> {
        self.handle_draw_solid_fill(
            payload,
            "draw_whiteness",
            "display:draw_whiteness:mask_present",
            [0xff, 0xff, 0xff, 0xff],
        )
        .await
    }

    pub(super) async fn handle_draw_invers(&mut self, payload: &[u8]) -> Result<()> {
        log_draw_base_if_verbose(self.log_config, payload, "draw_invers");
        // DRAW_INVERS shares its wire format (DrawBase + SpiceQMask) with
        // DRAW_BLACKNESS / DRAW_WHITENESS, so the shared solid-fill decoder slots in
        // unchanged — only the paint semantic differs.
        let SolidFillOutcome::Paint {
            base,
            masked_fallback,
        } = decode_draw_solid_fill(payload)?;

        if masked_fallback {
            warn_once!(
                "display:draw_invers:mask_present",
                "display: draw_invers: non-null mask, inverting unmasked"
            );
        }

        let rect = ltrb(&base.bbox);
        let Some(clip) = event_clip(&base, rect, "draw_invers") else {
            return Ok(());
        };
        self.events
            .emit(ChannelEvent::Invert {
                display_channel_id: self.channel_id,
                surface_id: base.surface_id,
                rect,
                clip,
                produced_at_secs: self.traffic.elapsed().as_secs_f64(),
            })
            .await;

        Ok(())
    }

    pub(super) async fn handle_copy_bits(&mut self, payload: &[u8]) -> Result<()> {
        log_draw_base_if_verbose(self.log_config, payload, "copy_bits");
        let CopyBitsOutcome::Copy { base, src_x, src_y } = decode_copy_bits(payload)?;
        let dest_rect = ltrb(&base.bbox);
        let Some(clip) = event_clip(&base, dest_rect, "copy_bits") else {
            return Ok(());
        };

        self.events
            .emit(ChannelEvent::CopyBits {
                display_channel_id: self.channel_id,
                surface_id: base.surface_id,
                src_x,
                src_y,
                dest_rect,
                clip,
                produced_at_secs: self.traffic.elapsed().as_secs_f64(),
            })
            .await;

        Ok(())
    }

    pub(super) async fn handle_draw_opaque(&mut self, payload: &[u8]) -> Result<()> {
        log_draw_base_if_verbose(self.log_config, payload, "draw_opaque");
        match decode_draw_opaque(payload)? {
            OpaqueOutcome::SkipNonOpPut { rop } => {
                warn_once!(
                    "display:draw_opaque:non_op_put",
                    "display: draw_opaque: unhandled ROP descriptor {:#x}, skipping",
                    rop
                );
                Ok(())
            }
            OpaqueOutcome::Paint {
                base,
                src_bitmap_offset,
                src_top,
                src_left,
                src_bottom,
                src_right,
            } => {
                self.decode_image_at_offset_and_emit(
                    payload,
                    "draw_opaque",
                    &base,
                    src_bitmap_offset,
                    src_top,
                    src_left,
                    src_bottom,
                    src_right,
                    CompositeMode::Overwrite,
                )
                .await
            }
        }
    }

    pub(super) async fn handle_draw_blend(&mut self, payload: &[u8]) -> Result<()> {
        log_draw_base_if_verbose(self.log_config, payload, "draw_blend");
        match decode_draw_blend(payload)? {
            BlendOutcome::SkipNonOpPut { rop } => {
                warn_once!(
                    "display:draw_blend:non_op_put",
                    "display: draw_blend: unhandled ROP descriptor {:#x}, skipping",
                    rop
                );
                Ok(())
            }
            BlendOutcome::Paint {
                base,
                copy,
                fixed_len,
            } => {
                self.decode_copy_image_and_emit(payload, "draw_blend", &base, &copy, fixed_len)
                    .await
            }
        }
    }

    pub(super) async fn handle_draw_transparent(&mut self, payload: &[u8]) -> Result<()> {
        log_draw_base_if_verbose(self.log_config, payload, "draw_transparent");
        let TransparentOutcome::Paint {
            base,
            chroma_rgba,
            src_bitmap_offset,
            src_top,
            src_left,
            src_bottom,
            src_right,
        } = decode_draw_transparent(payload)?;
        self.decode_image_at_offset_and_emit(
            payload,
            "draw_transparent",
            &base,
            src_bitmap_offset,
            src_top,
            src_left,
            src_bottom,
            src_right,
            CompositeMode::ChromaKey { chroma_rgba },
        )
        .await
    }

    pub(super) async fn handle_draw_alpha_blend(&mut self, payload: &[u8]) -> Result<()> {
        log_draw_base_if_verbose(self.log_config, payload, "draw_alpha_blend");
        let AlphaBlend {
            base,
            alpha,
            alpha_flags,
            src_bitmap_offset,
            src_top,
            src_left,
            src_bottom,
            src_right,
        } = decode_draw_alpha_blend(payload)?;
        if alpha_flags != 0 && alpha != 0 {
            warn_once!(
                "display:draw_alpha_blend:alpha_flags",
                "display: draw_alpha_blend: non-zero alpha_flags {:#x} ignored, painting with straight alpha",
                alpha_flags
            );
        }
        self.decode_image_at_offset_and_emit(
            payload,
            "draw_alpha_blend",
            &base,
            src_bitmap_offset,
            src_top,
            src_left,
            src_bottom,
            src_right,
            CompositeMode::AlphaBlend { alpha },
        )
        .await
    }
}
