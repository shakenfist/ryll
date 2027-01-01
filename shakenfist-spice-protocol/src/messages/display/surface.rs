//! Surface creation and destruction, and the monitors configuration.

use crate::messages::WireType;
use crate::reader::{BoundedReader, LinkError};

/// `SPICE_MSG_DISPLAY_SURFACE_CREATE` (server to client).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceCreate {
    pub surface_id: u32,
    pub width: u32,
    pub height: u32,
    /// A `surface_fmt::*` value.
    pub format: u32,
    /// `SPICE_SURFACE_FLAGS_*`: bit 0 is PRIMARY.
    pub flags: u32,
}

impl SurfaceCreate {
    /// The size on the wire, in bytes.
    pub const SIZE: usize = 20;
}

impl WireType for SurfaceCreate {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(SurfaceCreate {
            surface_id: r.read_u32()?,
            width: r.read_u32()?,
            height: r.read_u32()?,
            format: r.read_u32()?,
            flags: r.read_u32()?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        for v in [
            self.surface_id,
            self.width,
            self.height,
            self.format,
            self.flags,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
}

/// `SPICE_MSG_DISPLAY_SURFACE_DESTROY` (server to client).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceDestroy {
    pub surface_id: u32,
}

impl WireType for SurfaceDestroy {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(SurfaceDestroy {
            surface_id: r.read_u32()?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.surface_id.to_le_bytes());
    }
}

/// One head of a [`DisplayMonitorsConfig`] (spice.proto `Head`). Unlike
/// the vdagent's monitor positions, spice.proto makes `x` and `y`
/// unsigned here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayHead {
    pub monitor_id: u32,
    pub surface_id: u32,
    pub width: u32,
    pub height: u32,
    pub x: u32,
    pub y: u32,
    pub flags: u32,
}

impl DisplayHead {
    /// The size on the wire, in bytes.
    pub const SIZE: usize = 28;
}

impl WireType for DisplayHead {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(DisplayHead {
            monitor_id: r.read_u32()?,
            surface_id: r.read_u32()?,
            width: r.read_u32()?,
            height: r.read_u32()?,
            x: r.read_u32()?,
            y: r.read_u32()?,
            flags: r.read_u32()?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        for v in [
            self.monitor_id,
            self.surface_id,
            self.width,
            self.height,
            self.x,
            self.y,
            self.flags,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
}

/// `SPICE_MSG_DISPLAY_MONITORS_CONFIG` (server to client): a `u16` count,
/// a `u16` `max_allowed`, then that many [`DisplayHead`]s.
///
/// Not the guest agent's monitors message, which is
/// [`vd_agent::MonitorsConfig`](crate::messages::vd_agent::MonitorsConfig).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayMonitorsConfig {
    pub max_allowed: u16,
    /// At most `u16::MAX` heads, the most the count can say.
    pub heads: Vec<DisplayHead>,
}

impl WireType for DisplayMonitorsConfig {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        let count = r.read_u16()? as usize;
        let max_allowed = r.read_u16()?;
        r.check_count("monitors_config count", count, DisplayHead::SIZE)?;
        let mut heads = Vec::with_capacity(count);
        for _ in 0..count {
            heads.push(DisplayHead::read(r)?);
        }
        Ok(DisplayMonitorsConfig { max_allowed, heads })
    }

    fn write(&self, out: &mut Vec<u8>) {
        debug_assert!(self.heads.len() <= u16::MAX as usize);
        out.extend_from_slice(&(self.heads.len() as u16).to_le_bytes());
        out.extend_from_slice(&self.max_allowed.to_le_bytes());
        for head in &self.heads {
            head.write(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::le32;
    use super::*;
    use crate::messages::assert_round_trip;

    // --- Surface and monitors tests ---

    #[test]
    fn surface_messages_round_trip() {
        assert_round_trip(&SurfaceCreate {
            surface_id: 0,
            width: 1024,
            height: 768,
            format: crate::constants::surface_fmt::FMT_32_XRGB,
            flags: 1,
        });
        assert_round_trip(&SurfaceDestroy { surface_id: 3 });
    }

    #[test]
    fn surface_create_decodes_spice_proto_layout() {
        let data = le32(&[0, 1024, 768, 32, 1]);
        assert_eq!(
            SurfaceCreate::decode(&data).expect("decodes"),
            SurfaceCreate {
                surface_id: 0,
                width: 1024,
                height: 768,
                format: 32,
                flags: 1,
            }
        );
        assert!(SurfaceCreate::decode(&data[..19]).is_err());
        assert_eq!(
            SurfaceDestroy::decode(&[7, 0, 0, 0]),
            Ok(SurfaceDestroy { surface_id: 7 })
        );
        assert!(SurfaceDestroy::decode(&[7, 0, 0]).is_err());
    }

    fn head(monitor_id: u32) -> DisplayHead {
        DisplayHead {
            monitor_id,
            surface_id: 0,
            width: 1920,
            height: 1080,
            x: 1920 * monitor_id,
            y: 0,
            flags: 0,
        }
    }

    #[test]
    fn monitors_config_round_trips() {
        assert_round_trip(&DisplayHead { y: 10, ..head(1) });
        assert_round_trip(&DisplayMonitorsConfig {
            max_allowed: 4,
            heads: Vec::new(),
        });
        assert_round_trip(&DisplayMonitorsConfig {
            max_allowed: 4,
            heads: vec![head(0), head(1)],
        });
    }

    #[test]
    fn monitors_config_decodes_spice_proto_layout() {
        // uint16 count; uint16 max_allowed; Head (seven uint32s) * count.
        let mut data = vec![1, 0, 4, 0];
        data.extend_from_slice(&le32(&[0, 0, 1920, 1080, 0, 0, 0]));
        assert_eq!(
            DisplayMonitorsConfig::decode(&data).expect("decodes"),
            DisplayMonitorsConfig {
                max_allowed: 4,
                heads: vec![head(0)],
            }
        );
        // A count the body cannot hold is refused before reserving.
        data[0] = 2;
        assert!(matches!(
            DisplayMonitorsConfig::decode(&data),
            Err(LinkError::TooLarge { .. })
        ));
    }
}
