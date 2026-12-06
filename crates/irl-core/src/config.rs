//! Settings-derived configuration types.

use crate::consts;

/// The `hw_decode` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HwDecode {
    /// Probe the platform's device types in order, fall back to software.
    #[default]
    Auto,
    /// Software decode only.
    Off,
    /// CUDA/NVDEC only; fail the decoder open rather than fall back.
    Nvdec,
}

/// Outcome of parsing a stored `hw_decode` integer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwDecodeParse {
    /// Value mapped cleanly to a supported mode.
    Exact(HwDecode),
    /// Stored NVDEC on a platform without CUDA; degraded to `Auto`.
    NvdecUnavailable,
    /// Unrecognised integer; degraded to `Auto`.
    Unknown(i64),
}

impl HwDecodeParse {
    /// Effective decode mode to use.
    pub fn mode(self) -> HwDecode {
        match self {
            Self::Exact(mode) => mode,
            Self::NvdecUnavailable | Self::Unknown(_) => HwDecode::Auto,
        }
    }
}

impl HwDecode {
    /// Stored setting value (`0` Auto, `1` Off, `2` NVDEC).
    pub fn as_i64(self) -> i64 {
        match self {
            Self::Auto => 0,
            Self::Off => 1,
            Self::Nvdec => 2,
        }
    }

    /// Parse a stored value; unsupported or out-of-range values degrade to `Auto`.
    pub fn from_i64(value: i64, nvdec_available: bool) -> HwDecodeParse {
        match value {
            0 => HwDecodeParse::Exact(Self::Auto),
            1 => HwDecodeParse::Exact(Self::Off),
            2 if nvdec_available => HwDecodeParse::Exact(Self::Nvdec),
            2 => HwDecodeParse::NvdecUnavailable,
            other => HwDecodeParse::Unknown(other),
        }
    }
}

/// The three buffer watermarks, always derived and published together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Watermarks {
    /// Target fill (ms).
    pub target_ms: i32,
    /// Speed controller low watermark (ms).
    pub min_ms: i32,
    /// Fill at which drain speed peaks; also sizes the ring (ms).
    pub max_ms: i32,
}

impl Watermarks {
    /// `min = max(target / 2, 20)`, `max = target + 200`.
    pub fn derive(target_ms: i32) -> Self {
        let target_ms = if target_ms <= 0 {
            consts::DEFAULT_BUFFER_TARGET_MS as i32
        } else {
            target_ms.clamp(consts::BUFFER_TARGET_MIN_MS, consts::BUFFER_TARGET_MAX_MS)
        };
        let min_ms =
            (target_ms / consts::BUFFER_MIN_DIVISOR as i32).max(consts::BUFFER_MIN_FLOOR_MS as i32);
        Self {
            target_ms,
            min_ms,
            max_ms: target_ms + consts::BUFFER_MAX_EXTRA_MS as i32,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watermarks_derive_bounds_and_defaults() {
        assert_eq!(
            Watermarks::derive(120),
            Watermarks {
                target_ms: 120,
                min_ms: 60,
                max_ms: 320,
            }
        );
        assert_eq!(Watermarks::derive(20).min_ms, 20);
        assert_eq!(Watermarks::derive(42).min_ms, 21);
        assert_eq!(Watermarks::derive(0).target_ms, 120);
        assert_eq!(Watermarks::derive(-5).target_ms, 120);
        assert_eq!(
            Watermarks::derive(1).target_ms,
            consts::BUFFER_TARGET_MIN_MS
        );
        assert_eq!(
            Watermarks::derive(60_000).target_ms,
            consts::BUFFER_TARGET_MAX_MS
        );
        assert_eq!(Watermarks::derive(8000).max_ms, 8200);
    }

    #[test]
    fn hw_decode_parse_and_degradation() {
        for mode in [HwDecode::Auto, HwDecode::Off, HwDecode::Nvdec] {
            assert_eq!(
                HwDecode::from_i64(mode.as_i64(), true),
                HwDecodeParse::Exact(mode)
            );
        }
        assert_eq!(
            HwDecode::from_i64(2, false),
            HwDecodeParse::NvdecUnavailable
        );
        assert_eq!(HwDecode::from_i64(2, false).mode(), HwDecode::Auto);
        assert_eq!(HwDecode::from_i64(99, true), HwDecodeParse::Unknown(99));
        assert_eq!(HwDecode::from_i64(-1, true).mode(), HwDecode::Auto);
    }
}
