//! The stats surface, defined once: the proc-handler declaration, the calldata
//! writer and the websocket vendor's copy loop all iterate [`FIELDS`].

use std::ffi::CStr;

/// Calldata type of a stat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatKind {
    /// `long long`.
    Int,
    /// `double`.
    Float,
    /// `bool`.
    Bool,
}

impl StatKind {
    /// The calldata type name as it appears in a proc declaration.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Int => "int",
            Self::Float => "float",
            Self::Bool => "bool",
        }
    }
}

/// A value of one stat.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StatValue {
    /// Integer.
    Int(i64),
    /// Float.
    Float(f64),
    /// Bool.
    Bool(bool),
}

/// The stat fields in proc-declaration order, as compile-time `CStr` literals
/// so calldata and obs-websocket writers allocate nothing per call.
pub const FIELDS: &[(&CStr, StatKind)] = &[
    (c"buffer_fill_ms", StatKind::Int),
    (c"current_speed", StatKind::Float),
    (c"total_audio_frames", StatKind::Int),
    (c"total_video_frames", StatKind::Int),
    (c"pts_max_gap_ms", StatKind::Int),
    (c"audio_underruns", StatKind::Int),
    (c"audio_output_restarts", StatKind::Int),
    (c"video_delay_ms", StatKind::Int),
    (c"av_skew_ms", StatKind::Int),
    (c"audio_hold_ms", StatKind::Int),
    (c"reconnecting", StatKind::Bool),
];

/// A snapshot of every stat, in [`FIELDS`] order.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StatsSnapshot {
    /// Jitter buffer fill (ms).
    pub buffer_fill_ms: i64,
    /// Smoothed playback speed.
    pub current_speed: f64,
    /// Audio frames decoded this connection.
    pub total_audio_frames: i64,
    /// Video frames decoded this connection.
    pub total_video_frames: i64,
    /// Largest audio PTS gap this connection (ms).
    pub pts_max_gap_ms: i64,
    /// Underruns.
    pub audio_underruns: i64,
    /// Output clock restarts.
    pub audio_output_restarts: i64,
    /// Standing delay added to the video schedule (ms).
    pub video_delay_ms: i64,
    /// Video PTS minus audio PTS at arrival (ms).
    pub av_skew_ms: i64,
    /// Audio hold above Target Buffer (ms).
    pub audio_hold_ms: i64,
    /// Whether reconnecting.
    pub reconnecting: bool,
}

impl StatsSnapshot {
    /// Values in [`FIELDS`] order.
    pub fn values(&self) -> [StatValue; FIELDS.len()] {
        [
            StatValue::Int(self.buffer_fill_ms),
            StatValue::Float(self.current_speed),
            StatValue::Int(self.total_audio_frames),
            StatValue::Int(self.total_video_frames),
            StatValue::Int(self.pts_max_gap_ms),
            StatValue::Int(self.audio_underruns),
            StatValue::Int(self.audio_output_restarts),
            StatValue::Int(self.video_delay_ms),
            StatValue::Int(self.av_skew_ms),
            StatValue::Int(self.audio_hold_ms),
            StatValue::Bool(self.reconnecting),
        ]
    }
}

/// The `proc_handler_add` declaration string,
/// `void get_stats(out int buffer_fill_ms, out float current_speed, ...)`.
pub fn proc_declaration() -> String {
    let params: Vec<String> = FIELDS
        .iter()
        .map(|(name, kind)| format!("out {} {}", kind.as_str(), name.to_string_lossy()))
        .collect();
    format!("void get_stats({})", params.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DECLARATION: &str = "void get_stats(out int buffer_fill_ms, \
out float current_speed, \
out int total_audio_frames, out int total_video_frames, \
out int pts_max_gap_ms, out int audio_underruns, \
out int audio_output_restarts, \
out int video_delay_ms, out int av_skew_ms, out int audio_hold_ms, \
out bool reconnecting)";

    #[test]
    fn declaration_and_values_match_contract() {
        assert_eq!(proc_declaration(), DECLARATION);

        let snap = StatsSnapshot {
            buffer_fill_ms: 1,
            current_speed: 1.05,
            total_audio_frames: 2,
            total_video_frames: 3,
            pts_max_gap_ms: 4,
            audio_underruns: 5,
            audio_output_restarts: 6,
            video_delay_ms: 7,
            av_skew_ms: 8,
            audio_hold_ms: 9,
            reconnecting: true,
        };
        let values = snap.values();
        for ((name, kind), value) in FIELDS.iter().zip(values) {
            let ok = matches!(
                (kind, value),
                (StatKind::Int, StatValue::Int(_))
                    | (StatKind::Float, StatValue::Float(_))
                    | (StatKind::Bool, StatValue::Bool(_))
            );
            assert!(ok, "{name:?} mismatched {value:?}");
        }
    }
}
