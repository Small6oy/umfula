//! Small video helpers shared by the outputs: parameter sets from the SDP,
//! hub frames (length-prefixed NAL units) as Annex-B, and RTP time as an
//! ever-growing count.

use std::time::{Duration, Instant};

use crate::hub::{Codec, StreamInfo, Track};

/// The stream's video track, when it is H.264 or H.265.
pub fn video_track(info: &StreamInfo) -> Option<(usize, &Track)> {
    info.tracks.iter().enumerate().find(|(_, t)| t.is_video() && matches!(t.codec, Codec::H264 | Codec::H265))
}

/// SPS/PPS (and VPS) from the SDP, as NAL units.
pub fn param_sets(t: &Track) -> Vec<Vec<u8>> {
    let Some(fmtp) = t.fmtp.as_deref() else { return Vec::new() };
    let keys: &[&str] = match t.codec {
        Codec::H264 => &["sprop-parameter-sets"],
        _ => &["sprop-vps", "sprop-sps", "sprop-pps"],
    };
    keys.iter()
        .filter_map(|k| crate::sdp::fmtp_param(fmtp, k))
        .flat_map(crate::h264::sprop_nals)
        .collect()
}

pub fn nal_type(codec: Codec, nal: &[u8]) -> u8 {
    match (codec, nal.first()) {
        (Codec::H264, Some(b)) => b & 0x1f,
        (_, Some(b)) => (b >> 1) & 0x3f,
        _ => 0,
    }
}

/// NAL type of the sequence parameter set.
pub fn sps_type(codec: Codec) -> u8 {
    if codec == Codec::H264 { 7 } else { 33 }
}

/// A frame as Annex-B, with `params` in front of a key frame that came
/// without its own SPS.
pub fn annex_b(codec: Codec, params: &[Vec<u8>], data: &[u8], key: bool) -> Vec<u8> {
    let nals = crate::rtp::nal_units(data);
    let mut out = Vec::with_capacity(data.len() + 64);
    if key && !nals.iter().any(|n| nal_type(codec, n) == sps_type(codec)) {
        for p in params {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(p);
        }
    }
    for nal in nals {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    out
}

/// A track's RTP time as an ever-growing count from the first frame.
#[derive(Default)]
pub struct Timeline {
    last: Option<u32>,
    ext: u64,
    start: Option<Instant>,
}

impl Timeline {
    /// The real time of a mapped frame: arrival of the first frame plus
    /// the media time since.
    pub fn wall(&mut self, t: u64, rate: u64) -> Instant {
        *self.start.get_or_insert_with(Instant::now) + Duration::from_micros(t * 1_000_000 / rate)
    }

    /// The time of the frame last mapped (0 before the first).
    pub fn now(&self) -> u64 {
        self.ext
    }

    /// Moves the time on by `ticks` without a frame, so frames sent in
    /// between (a replay) keep their own, strictly growing times.
    pub fn skip(&mut self, ticks: u64) {
        self.ext = self.ext.saturating_add(ticks);
    }

    pub fn map(&mut self, ts: u32) -> u64 {
        if let Some(last) = self.last {
            let step = ts.wrapping_sub(last) as i32;
            // A step back (rare: reordered audio) keeps the time where it is.
            self.ext = self.ext.saturating_add_signed(step.max(0) as i64);
        }
        self.last = Some(ts);
        self.ext
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_wraps() {
        let mut t = Timeline::default();
        assert_eq!(t.map(u32::MAX - 10), 0);
        assert_eq!(t.map(5), 16);
        assert_eq!(t.map(3), 16, "a step back holds");
    }

    #[test]
    fn timeline_skip_moves_later_frames() {
        let mut t = Timeline::default();
        assert_eq!(t.map(1000), 0);
        t.skip(5);
        assert_eq!(t.now(), 5);
        assert_eq!(t.map(4600), 3605);
    }
}
