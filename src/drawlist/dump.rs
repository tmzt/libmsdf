//! **Frame dumps**: a lowered frame as bytes, for measuring it away from the
//! app that drew it (frame cost plan, `docs/design/20261212_01_FRAME_COST_PLAN.md`,
//! step 1).
//!
//! An app writes one with [`FrameDump::to_bytes`] from the [`SdfFrame`] it
//! renders, the target's size and scale, and (optionally) the glyph table and
//! atlas pixels its renderer was filled from. libmsdf's `frame_cost` example
//! prints the plan's cost model for a dump, and `frame_time` renders it and
//! measures the GPU time of the pass.
//!
//! The format is little-endian:
//!
//! ```text
//! magic        8 bytes  "LMSDFDMP"
//! version      u32      1
//! width        u32      target width in pixels
//! height       u32      target height in pixels
//! scale        f32      pixels per draw-list unit
//! draws        u32      count, then 28 f32 per command (pos, size, color,
//!                       params, xform, clip, as SdfDrawCmd lays them out)
//! chars        u32      count, then the char buffer's u32s
//! params       u32      count, then 4 f32 per param bank row
//! glyph_table  u32      count, then the table's u32s (8 per entry)
//! atlas        u32 x 4  width, height, layers, byte count; then RGBA8 bytes,
//!                       layer-major (zero bytes when no atlas is dumped)
//! ```

use super::SdfFrame;
use crate::core::sdf::SdfDrawCmd;

const MAGIC: &[u8; 8] = b"LMSDFDMP";
const VERSION: u32 = 1;
const CMD_F32S: usize = 28;

/// A lowered frame with what is needed to render it again.
#[derive(Clone, Debug, Default)]
pub struct FrameDump {
    /// Target width in pixels.
    pub width: u32,
    /// Target height in pixels.
    pub height: u32,
    /// Pixels per draw-list unit (the `scale` passed to the render call).
    pub scale: f32,
    /// The lowered frame: draws, char buffer and param bank.
    pub frame: SdfFrame,
    /// The renderer's glyph table, 8 u32s per entry
    /// ([`crate::drawlist::AtlasSet::glyph_table_u32s`]); empty if not dumped.
    pub glyph_table: Vec<u32>,
    /// The atlas texture's `[width, height, layers]`; zeros if not dumped.
    pub atlas_extent: [u32; 3],
    /// The atlas texture's RGBA8 bytes, layer-major
    /// ([`crate::drawlist::AtlasSet::to_rgba_bytes`]); empty if not dumped.
    pub atlas_rgba: Vec<u8>,
}

/// Why bytes could not be read as a [`FrameDump`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrameDumpError {
    /// The bytes do not start with the dump's magic.
    NotADump,
    /// A version this build does not read.
    Version(u32),
    /// The bytes end before the counts they declare.
    Truncated,
}

impl std::fmt::Display for FrameDumpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameDumpError::NotADump => write!(f, "not a libmsdf frame dump"),
            FrameDumpError::Version(v) => write!(f, "frame dump version {v} is not read here"),
            FrameDumpError::Truncated => write!(f, "frame dump is truncated"),
        }
    }
}

impl std::error::Error for FrameDumpError {}

impl FrameDump {
    /// A dump of `frame` at `width` x `height` pixels and `scale`, with no
    /// glyph table or atlas.
    pub fn new(frame: SdfFrame, width: u32, height: u32, scale: f32) -> Self {
        Self {
            width,
            height,
            scale,
            frame,
            ..Self::default()
        }
    }

    /// The dump as bytes, in the format of the module documentation.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        put_u32(&mut out, VERSION);
        put_u32(&mut out, self.width);
        put_u32(&mut out, self.height);
        put_f32(&mut out, self.scale);
        put_u32(&mut out, self.frame.draws.len() as u32);
        for d in &self.frame.draws {
            for v in cmd_f32s(d) {
                put_f32(&mut out, v);
            }
        }
        put_u32(&mut out, self.frame.char_buffer.len() as u32);
        for &c in &self.frame.char_buffer {
            put_u32(&mut out, c);
        }
        put_u32(&mut out, self.frame.param_bank.len() as u32);
        for row in &self.frame.param_bank {
            for &v in row {
                put_f32(&mut out, v);
            }
        }
        put_u32(&mut out, self.glyph_table.len() as u32);
        for &g in &self.glyph_table {
            put_u32(&mut out, g);
        }
        for v in self.atlas_extent {
            put_u32(&mut out, v);
        }
        put_u32(&mut out, self.atlas_rgba.len() as u32);
        out.extend_from_slice(&self.atlas_rgba);
        out
    }

    /// Read a dump written by [`FrameDump::to_bytes`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, FrameDumpError> {
        let mut r = Reader { bytes, at: 0 };
        if r.take(8).ok_or(FrameDumpError::NotADump)? != MAGIC {
            return Err(FrameDumpError::NotADump);
        }
        let version = r.u32()?;
        if version != VERSION {
            return Err(FrameDumpError::Version(version));
        }
        let width = r.u32()?;
        let height = r.u32()?;
        let scale = r.f32()?;
        let n = r.count(CMD_F32S * 4)?;
        let mut draws = Vec::with_capacity(n);
        for _ in 0..n {
            let mut v = [0.0f32; CMD_F32S];
            for x in &mut v {
                *x = r.f32()?;
            }
            draws.push(cmd_from_f32s(&v));
        }
        let n = r.count(4)?;
        let mut char_buffer = Vec::with_capacity(n);
        for _ in 0..n {
            char_buffer.push(r.u32()?);
        }
        let n = r.count(16)?;
        let mut param_bank = Vec::with_capacity(n);
        for _ in 0..n {
            param_bank.push([r.f32()?, r.f32()?, r.f32()?, r.f32()?]);
        }
        let n = r.count(4)?;
        let mut glyph_table = Vec::with_capacity(n);
        for _ in 0..n {
            glyph_table.push(r.u32()?);
        }
        let atlas_extent = [r.u32()?, r.u32()?, r.u32()?];
        let n = r.count(1)?;
        let atlas_rgba = r.take(n).ok_or(FrameDumpError::Truncated)?.to_vec();
        Ok(Self {
            width,
            height,
            scale,
            frame: SdfFrame {
                draws,
                char_buffer,
                param_bank,
                culled: 0,
            },
            glyph_table,
            atlas_extent,
            atlas_rgba,
        })
    }
}

fn cmd_f32s(d: &SdfDrawCmd) -> [f32; CMD_F32S] {
    let mut v = [0.0f32; CMD_F32S];
    v[0..2].copy_from_slice(&d.pos);
    v[2..4].copy_from_slice(&d.size);
    v[4..8].copy_from_slice(&d.color);
    v[8..12].copy_from_slice(&d.params);
    v[12..16].copy_from_slice(&d.xform);
    v[16..20].copy_from_slice(&d.clip);
    v
}

fn cmd_from_f32s(v: &[f32; CMD_F32S]) -> SdfDrawCmd {
    let a2 = |i: usize| [v[i], v[i + 1]];
    let a4 = |i: usize| [v[i], v[i + 1], v[i + 2], v[i + 3]];
    SdfDrawCmd {
        pos: a2(0),
        size: a2(2),
        color: a4(4),
        params: a4(8),
        xform: a4(12),
        clip: a4(16),
    }
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_f32(out: &mut Vec<u8>, v: f32) {
    out.extend_from_slice(&v.to_bits().to_le_bytes());
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let s = self.bytes.get(self.at..end)?;
        self.at = end;
        Some(s)
    }

    fn u32(&mut self) -> Result<u32, FrameDumpError> {
        let b = self.take(4).ok_or(FrameDumpError::Truncated)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn f32(&mut self) -> Result<f32, FrameDumpError> {
        Ok(f32::from_bits(self.u32()?))
    }

    /// A count whose items take `item_bytes` each, refused when the bytes left
    /// cannot hold them (so a corrupt count cannot ask for a huge allocation).
    fn count(&mut self, item_bytes: usize) -> Result<usize, FrameDumpError> {
        let n = self.u32()? as usize;
        let left = self.bytes.len() - self.at;
        if n.checked_mul(item_bytes).is_none_or(|b| b > left) {
            return Err(FrameDumpError::Truncated);
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dump_round_trips() {
        let cmd = SdfDrawCmd {
            pos: [1.0, 2.0],
            size: [3.0, 4.0],
            color: [0.1, 0.2, 0.3, 0.4],
            params: [8.0, 6.0, 0.15, f32::from_bits(0x0003_0005)],
            xform: [0.0, 1.0, 2.0, 0.5],
            clip: [-1e30, -1e30, 1e30, 1e30],
        };
        let dump = FrameDump {
            width: 1080,
            height: 2316,
            scale: 2.8125,
            frame: SdfFrame {
                draws: vec![cmd; 3],
                char_buffer: vec![7, 8, 9],
                param_bank: vec![[1.0, 2.0, 3.0, 4.0]],
                culled: 0,
            },
            glyph_table: (0..16).collect(),
            atlas_extent: [2, 1, 1],
            atlas_rgba: vec![1, 2, 3, 4, 5, 6, 7, 8],
        };
        let back = FrameDump::from_bytes(&dump.to_bytes()).unwrap();
        assert_eq!(back.width, 1080);
        assert_eq!(back.height, 2316);
        assert_eq!(back.scale, 2.8125);
        assert_eq!(back.frame.draws.len(), 3);
        assert_eq!(back.frame.draws[2].params[3].to_bits(), 0x0003_0005);
        assert_eq!(back.frame.draws[0].clip, cmd.clip);
        assert_eq!(back.frame.char_buffer, vec![7, 8, 9]);
        assert_eq!(back.frame.param_bank, vec![[1.0, 2.0, 3.0, 4.0]]);
        assert_eq!(back.glyph_table, dump.glyph_table);
        assert_eq!(back.atlas_extent, [2, 1, 1]);
        assert_eq!(back.atlas_rgba, dump.atlas_rgba);
    }

    #[test]
    fn a_bad_dump_is_refused() {
        assert_eq!(
            FrameDump::from_bytes(b"nope").unwrap_err(),
            FrameDumpError::NotADump
        );
        let mut bytes = FrameDump::new(SdfFrame::default(), 1, 1, 1.0).to_bytes();
        bytes.truncate(bytes.len() - 2);
        assert_eq!(
            FrameDump::from_bytes(&bytes).unwrap_err(),
            FrameDumpError::Truncated
        );
    }
}
