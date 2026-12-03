//! Conversion: what a client accepts, and turning a stream into that.
//!
//! By default every client gets a stream as the camera sends it. A client
//! may say what it accepts (a video codec, a size and bitrate cap, an audio
//! codec), and some outputs have fixed needs (HLS: H.264 + AAC). When the
//! stream already fits, the client reads it as is. When it does not, the
//! client reads a *derived* stream, `<stream>@<spec>`, whose tracks are
//! copied where they fit and converted where they do not. One derived
//! stream serves every client that wants the same thing, and like any
//! on-demand stream it runs only while someone reads it.
//!
//! The codec work happens in a helper process (`umfula-conv`, hardware
//! video through VA-API), so a codec crash cannot take umfula down.

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::hub::{Codec, StreamInfo, Track};
use crate::sdp;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    H264,
    H265,
}

impl VideoCodec {
    pub fn token(self) -> &'static str {
        match self {
            VideoCodec::H264 => "h264",
            VideoCodec::H265 => "h265",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            VideoCodec::H264 => "H.264",
            VideoCodec::H265 => "H.265",
        }
    }
    fn of(codec: Codec) -> Option<Self> {
        match codec {
            Codec::H264 => Some(VideoCodec::H264),
            Codec::H265 => Some(VideoCodec::H265),
            _ => None,
        }
    }
    fn hub(self) -> Codec {
        match self {
            VideoCodec::H264 => Codec::H264,
            VideoCodec::H265 => Codec::H265,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioCodec {
    Aac,
    Opus,
    Pcma,
    Pcmu,
}

impl AudioCodec {
    pub fn token(self) -> &'static str {
        match self {
            AudioCodec::Aac => "aac",
            AudioCodec::Opus => "opus",
            AudioCodec::Pcma => "pcma",
            AudioCodec::Pcmu => "pcmu",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            AudioCodec::Aac => "AAC",
            AudioCodec::Opus => "Opus",
            AudioCodec::Pcma => "G.711 A-law",
            AudioCodec::Pcmu => "G.711 µ-law",
        }
    }
    fn from_token(t: &str) -> Option<Self> {
        Some(match t {
            "aac" => AudioCodec::Aac,
            "opus" => AudioCodec::Opus,
            "pcma" => AudioCodec::Pcma,
            "pcmu" => AudioCodec::Pcmu,
            _ => return None,
        })
    }
    /// What an incoming audio track is, from its codec and rtpmap.
    pub(crate) fn of(t: &Track) -> Option<Self> {
        match t.codec {
            Codec::Aac => Some(AudioCodec::Aac),
            Codec::Passthrough => AudioCodec::from_token(&encoding(t)),
            _ => None,
        }
    }
}

/// The encoding name of a track, lower case (`pcma`, `opus`, `h264`).
fn encoding(t: &Track) -> String {
    t.rtpmap.as_deref().and_then(|r| r.split('/').next()).unwrap_or("").to_ascii_lowercase()
}

/// What a client accepts. Empty lists accept anything; the first entry is
/// what umfula converts to when the stream has none of them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Want {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub video: Vec<VideoCodec>,
    /// Largest picture height, e.g. 720.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u32>,
    /// Video bitrate cap in kbit/s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_kbps: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio: Vec<AudioCodec>,
    /// No sound at all.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_audio: bool,
    /// Adaptive bitrate (`abr`): the video is always re-encoded, and its
    /// bitrate follows the viewers while it runs (the lowest of their asks,
    /// see `ClientStats::want_kbps`). HomeKit live view and Matter use it:
    /// they ask for a size and a bitrate and change the bitrate as the
    /// network changes. `max_kbps` is then only the first ask and is left out
    /// of the derived stream's name, so a new ask does not need a new stream.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub adaptive: bool,
}

impl Want {
    /// Accepts anything: the stream as it is.
    pub fn is_any(&self) -> bool {
        *self == Want::default()
    }

    pub fn video(codecs: &[VideoCodec]) -> Self {
        Self { video: codecs.to_vec(), ..Default::default() }
    }

    /// An output's fixed needs, narrowed by what the owner chose for the
    /// client. Where both name codecs, the owner's choice wins if the output
    /// accepts it; otherwise the output's.
    pub fn merge(output: &Want, owner: &Want) -> Want {
        fn pick<T: Copy + PartialEq>(out: &[T], own: &[T]) -> Vec<T> {
            if out.is_empty() {
                return own.to_vec();
            }
            let both: Vec<T> = own.iter().copied().filter(|c| out.contains(c)).collect();
            if both.is_empty() { out.to_vec() } else { both }
        }
        Want {
            video: pick(&output.video, &owner.video),
            max_height: match (output.max_height, owner.max_height) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
            max_kbps: match (output.max_kbps, owner.max_kbps) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
            audio: pick(&output.audio, &owner.audio),
            no_audio: output.no_audio || owner.no_audio,
            adaptive: output.adaptive || owner.adaptive,
        }
    }

    /// Short, stable text for the derived stream's name: `h265.720p.aac`.
    pub fn spec(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.video.is_empty() {
            parts.push(self.video.iter().map(|c| c.token()).collect::<Vec<_>>().join("+"));
        }
        if let Some(h) = self.max_height {
            parts.push(format!("{h}p"));
        }
        if let Some(k) = self.max_kbps {
            parts.push(format!("{k}k"));
        }
        if self.adaptive {
            parts.push("abr".into());
        }
        if self.no_audio {
            parts.push("noaudio".into());
        } else if !self.audio.is_empty() {
            parts.push(self.audio.iter().map(|c| c.token()).collect::<Vec<_>>().join("+"));
        }
        parts.join(".")
    }

    /// Reads `spec()` back. Also accepts `g711` for either G.711.
    pub fn parse(spec: &str) -> Result<Want, String> {
        let mut w = Want::default();
        for part in spec.split('.').map(str::trim).filter(|p| !p.is_empty()) {
            let p = part.to_ascii_lowercase();
            if p == "noaudio" {
                w.no_audio = true;
            } else if p == "abr" {
                w.adaptive = true;
            } else if let Some(h) = p.strip_suffix('p').and_then(|n| n.parse::<u32>().ok()) {
                if !(120..=4320).contains(&h) {
                    return Err(format!("{h}p is not a picture height umfula can scale to"));
                }
                w.max_height = Some(h);
            } else if let Some(k) = p.strip_suffix('k').and_then(|n| n.parse::<u32>().ok()) {
                if !(64..=100_000).contains(&k) {
                    return Err(format!("{k} kbit/s is out of range"));
                }
                w.max_kbps = Some(k);
            } else {
                for t in p.split('+') {
                    match t {
                        "h264" | "avc" => push(&mut w.video, VideoCodec::H264),
                        "h265" | "hevc" => push(&mut w.video, VideoCodec::H265),
                        "g711" => {
                            push(&mut w.audio, AudioCodec::Pcmu);
                            push(&mut w.audio, AudioCodec::Pcma);
                        }
                        other => match AudioCodec::from_token(other) {
                            Some(a) => push(&mut w.audio, a),
                            None => return Err(format!("unknown format {other:?}")),
                        },
                    }
                }
            }
        }
        Ok(w)
    }

    /// From an RTSP URL query: `?video=h265&height=720&kbps=1500&audio=aac`.
    pub fn from_query(query: &str) -> Option<Result<Want, String>> {
        let mut parts = Vec::new();
        for kv in query.split('&') {
            let Some((k, v)) = kv.split_once('=') else { continue };
            let v = v.split('/').next().unwrap_or(v); // players append the track
            match k {
                "video" | "audio" => parts.push(v.to_string()),
                "height" => parts.push(format!("{v}p")),
                "kbps" => parts.push(format!("{v}k")),
                "abr" if v != "0" => parts.push("abr".into()),
                _ => {}
            }
        }
        (!parts.is_empty()).then(|| Want::parse(&parts.join(".")))
    }

    /// For the page: "H.265, up to 720p, AAC".
    pub fn describe(&self) -> String {
        if self.is_any() {
            return "as the camera sends it".into();
        }
        let mut out: Vec<String> = Vec::new();
        if !self.video.is_empty() {
            out.push(self.video.iter().map(|c| c.label()).collect::<Vec<_>>().join(" or "));
        }
        if let Some(h) = self.max_height {
            out.push(format!("up to {h}p"));
        }
        if let Some(k) = self.max_kbps {
            out.push(format!("up to {k} kbit/s"));
        }
        if self.adaptive {
            out.push("bitrate follows the viewer".into());
        }
        if self.no_audio {
            out.push("no sound".into());
        } else if !self.audio.is_empty() {
            out.push(format!("sound as {}", self.audio.iter().map(|c| c.label()).collect::<Vec<_>>().join(" or ")));
        }
        out.join(", ")
    }
}

fn push<T: PartialEq>(v: &mut Vec<T>, x: T) {
    if !v.contains(&x) {
        v.push(x);
    }
}

/// The name of the derived stream that gives `base` in the form `want`.
pub fn derived_name(base: &str, want: &Want) -> String {
    format!("{base}@{}", want.spec())
}

/// Splits `cam@h265` into the base name and what it asks for.
pub fn split_derived(name: &str) -> Option<(&str, Result<Want, String>)> {
    let (base, spec) = name.split_once('@')?;
    Some((base, Want::parse(spec)))
}

/// What happens to one track of the base stream.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Copy,
    Drop { why: String },
    Video { to: VideoCodec, max_height: Option<u32>, kbps: u32, why: String },
    Audio { to: AudioCodec, rate: u32, channels: u32, why: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// One step per base track, in order.
    pub steps: Vec<Step>,
}

impl Plan {
    pub fn converts(&self) -> bool {
        self.steps.iter().any(|s| matches!(s, Step::Video { .. } | Step::Audio { .. }))
    }
    pub fn changes(&self) -> bool {
        self.steps.iter().any(|s| *s != Step::Copy)
    }
}

/// The want that names a conversion: only what the plan actually changes.
/// Clients whose wants lead to the same changes share one conversion (HLS's
/// "H.264 + AAC" and a player's "H.264" on an H.265 + AAC camera are the
/// same work).
pub fn canonical(plan: &Plan, want: &Want) -> Want {
    let mut w = Want::default();
    for s in &plan.steps {
        match s {
            Step::Video { to, max_height, .. } => {
                w.video = vec![*to];
                w.max_height = *max_height;
                // Adaptive: the rate is the viewers' and changes while the stream runs.
                w.max_kbps = if want.adaptive { None } else { want.max_kbps };
                w.adaptive = want.adaptive;
            }
            Step::Audio { to, .. } => w.audio = vec![*to],
            Step::Drop { .. } => w.no_audio = true,
            Step::Copy => {}
        }
    }
    w
}

/// What the base stream is like, beyond its tracks: picture height (from
/// the SPS, when known) and the video bitrate measured lately.
#[derive(Debug, Clone, Copy, Default)]
pub struct Measured {
    pub height: Option<u32>,
    pub video_kbps: Option<u32>,
}

/// Decides per track: copy, drop, or convert (and to what).
pub fn plan(info: &StreamInfo, want: &Want, m: Measured) -> Plan {
    let steps = info
        .tracks
        .iter()
        .map(|t| {
            if t.is_video() {
                plan_video(t, want, m)
            } else if t.media == "audio" {
                plan_audio(t, want)
            } else {
                Step::Copy
            }
        })
        .collect();
    Plan { steps }
}

fn plan_video(t: &Track, want: &Want, m: Measured) -> Step {
    let Some(have) = VideoCodec::of(t.codec) else { return Step::Copy };
    let codec_ok = want.video.is_empty() || want.video.contains(&have);
    let height_ok = match (want.max_height, m.height) {
        (Some(max), Some(h)) => h <= max,
        _ => true,
    };
    // 10 % over the cap is the camera's own variation, not worth a re-encode.
    let rate_ok = match (want.max_kbps, m.video_kbps) {
        (Some(max), Some(k)) => k <= max + max / 10,
        _ => true,
    };
    if codec_ok && height_ok && rate_ok && !want.adaptive {
        return Step::Copy;
    }
    let to = if codec_ok { have } else { want.video[0] };
    let mut why = Vec::new();
    if !codec_ok {
        why.push(format!("needs {}", want.video.iter().map(|c| c.label()).collect::<Vec<_>>().join(" or ")));
    }
    if !height_ok {
        why.push(format!("up to {}p", want.max_height.unwrap_or(0)));
    }
    if want.adaptive {
        why.push("bitrate follows the viewer".into());
    } else if !rate_ok {
        why.push(format!("up to {} kbit/s", want.max_kbps.unwrap_or(0)));
    }
    let max_height = want.max_height.filter(|max| m.height.is_none_or(|h| h > *max));
    Step::Video { to, max_height, kbps: target_kbps(have, to, want, m), why: why.join(", ") }
}

/// The bitrate for a converted video track: the owner's cap, else the
/// source's own rate adjusted for the codec and size change.
fn target_kbps(from: VideoCodec, to: VideoCodec, want: &Want, m: Measured) -> u32 {
    let source = m.video_kbps.unwrap_or(2000).max(200) as f64;
    // Measured on .5's UHD 630 (2026-12-02): its hardware H.265 is no better
    // per bit than its H.264 (25.5 vs 26.2 dB at 3 Mbit/s, 1440p), so going
    // to H.265 keeps the source's rate; a smaller stream takes a bitrate cap.
    let codec = match (from, to) {
        (VideoCodec::H265, VideoCodec::H264) => 1.5,
        _ => 1.0,
    };
    let scale = match (want.max_height, m.height) {
        (Some(max), Some(h)) if h > max => (max as f64 / h as f64).powi(2),
        _ => 1.0,
    };
    let auto = (source * codec * scale).round() as u32;
    let auto = auto.max(150);
    match want.max_kbps {
        Some(cap) => auto.min(cap),
        None => auto,
    }
}

fn plan_audio(t: &Track, want: &Want) -> Step {
    if want.no_audio {
        return Step::Drop { why: "no sound wanted".into() };
    }
    let have = AudioCodec::of(t);
    if want.audio.is_empty() || have.is_some_and(|h| want.audio.contains(&h)) {
        return Step::Copy;
    }
    // L16 (uncompressed, e.g. Wyze cameras through wyze-bridge) is decoded too, but no client takes it as is.
    if have.is_none() && encoding(t) != "l16" {
        // G.722, G.726: the converter has no decoder for these.
        return Step::Drop { why: format!("umfula cannot convert {} sound", t.label()) };
    }
    let to = want.audio[0];
    let in_rate = t.clock_rate.max(8000);
    let rate = match to {
        AudioCodec::Opus => 48_000,
        AudioCodec::Pcma | AudioCodec::Pcmu => 8000,
        // HKSV and most players want 16 kHz or more.
        AudioCodec::Aac => in_rate.clamp(16_000, 48_000),
    };
    let channels = match to {
        AudioCodec::Pcma | AudioCodec::Pcmu => 1,
        _ => channels(t).min(2),
    };
    let _ = have;
    Step::Audio {
        to,
        rate,
        channels,
        why: format!("needs {}", want.audio.iter().map(|c| c.label()).collect::<Vec<_>>().join(" or ")),
    }
}

fn channels(t: &Track) -> u32 {
    t.rtpmap.as_deref().and_then(|r| r.split('/').nth(2)).and_then(|c| c.parse().ok()).unwrap_or(1)
}

/// For the page: one line per track that changes.
pub fn summary(info: &StreamInfo, plan: &Plan) -> Value {
    let tracks: Vec<Value> = info
        .tracks
        .iter()
        .zip(&plan.steps)
        .map(|(t, s)| {
            let from = track_label(t);
            match s {
                Step::Copy => json!({ "media": t.media, "from": from, "action": "copy" }),
                Step::Drop { why } => json!({ "media": t.media, "from": from, "action": "drop", "why": why }),
                Step::Video { to, max_height, kbps, why } => json!({
                    "media": t.media, "from": from, "action": "convert",
                    "to": to.label(), "max_height": max_height, "kbps": kbps, "why": why,
                }),
                Step::Audio { to, rate, why, .. } => json!({
                    "media": t.media, "from": from, "action": "convert",
                    "to": to.label(), "rate": rate, "why": why,
                }),
            }
        })
        .collect();
    json!({ "converts": plan.converts(), "changes": plan.changes(), "tracks": tracks })
}

/// "H.264", "AAC", "PCMA" for the page.
pub fn track_label(t: &Track) -> String {
    if let Some(v) = VideoCodec::of(t.codec) {
        return v.label().into();
    }
    match AudioCodec::of(t) {
        Some(a) => a.label().into(),
        None => encoding(t).to_ascii_uppercase(),
    }
}

// ---------------------------------------------------------------- tracks out

/// The outgoing track for a converted audio track.
pub fn audio_track(src: &Track, to: AudioCodec, rate: u32, channels: u32, config: Option<&[u8]>, taken: &[u8]) -> Option<Track> {
    let dynamic_pt = || {
        if src.payload_type >= 96 {
            src.payload_type
        } else {
            (96..=127).find(|p| !taken.contains(p)).unwrap_or(97)
        }
    };
    Some(match to {
        AudioCodec::Aac => {
            let hex: String = config?.iter().map(|b| format!("{b:02X}")).collect();
            Track {
                media: "audio".into(),
                codec: Codec::Aac,
                payload_type: dynamic_pt(),
                clock_rate: rate,
                rtpmap: Some(format!("MPEG4-GENERIC/{rate}/{channels}")),
                fmtp: sdp::out_fmtp(Codec::Aac, Some(&format!("config={hex}"))),
            }
        }
        AudioCodec::Opus => Track {
            media: "audio".into(),
            codec: Codec::Passthrough,
            payload_type: dynamic_pt(),
            clock_rate: 48_000,
            // RFC 7587: always /48000/2, whatever is inside.
            rtpmap: Some("opus/48000/2".into()),
            fmtp: Some(if channels > 1 { "sprop-stereo=1" } else { "sprop-stereo=0" }.into()),
        },
        AudioCodec::Pcmu | AudioCodec::Pcma => Track {
            media: "audio".into(),
            codec: Codec::Passthrough,
            payload_type: if to == AudioCodec::Pcmu { 0 } else { 8 },
            clock_rate: 8000,
            rtpmap: Some(format!("{}/8000", if to == AudioCodec::Pcmu { "PCMU" } else { "PCMA" })),
            fmtp: None,
        },
    })
}

/// The outgoing track for converted video, from the parameter sets of its
/// first key frame.
pub fn video_track(src: &Track, to: VideoCodec, params: &[Bytes]) -> Track {
    use base64::Engine;
    let b64 = |b: &Bytes| base64::engine::general_purpose::STANDARD.encode(b);
    let kind = |p: &Bytes| match to {
        VideoCodec::H264 => p.first().map(|b| b & 0x1f).unwrap_or(0),
        VideoCodec::H265 => p.first().map(|b| (b >> 1) & 0x3f).unwrap_or(0),
    };
    let find = |t: u8| params.iter().filter(move |p| kind(p) == t);
    let fmtp = match to {
        VideoCodec::H264 => {
            let sps: Vec<&Bytes> = find(7).collect();
            let pps: Vec<&Bytes> = find(8).collect();
            let mut f = "packetization-mode=1".to_string();
            if let Some(s) = sps.first().filter(|s| s.len() >= 4) {
                f.push_str(&format!(";profile-level-id={:02X}{:02X}{:02X}", s[1], s[2], s[3]));
            }
            let sets: Vec<String> = sps.iter().chain(pps.iter()).map(|p| b64(p)).collect();
            if !sets.is_empty() {
                f.push_str(&format!(";sprop-parameter-sets={}", sets.join(",")));
            }
            f
        }
        VideoCodec::H265 => {
            let mut f = Vec::new();
            for (t, key) in [(32u8, "sprop-vps"), (33, "sprop-sps"), (34, "sprop-pps")] {
                if let Some(p) = find(t).next() {
                    f.push(format!("{key}={}", b64(p)));
                }
            }
            f.join(";")
        }
    };
    Track {
        media: "video".into(),
        codec: to.hub(),
        payload_type: if src.payload_type >= 96 { src.payload_type } else { 96 },
        clock_rate: 90_000,
        rtpmap: Some(format!("{}/90000", if to == VideoCodec::H264 { "H264" } else { "H265" })),
        fmtp: Some(fmtp).filter(|f| !f.is_empty()),
    }
}

/// Is `nal` a parameter set (SPS/PPS, or VPS/SPS/PPS)?
pub fn is_param(codec: VideoCodec, nal: &[u8]) -> bool {
    match codec {
        VideoCodec::H264 => matches!(nal.first().map(|b| b & 0x1f), Some(7 | 8)),
        VideoCodec::H265 => matches!(nal.first().map(|b| (b >> 1) & 0x3f), Some(32..=34)),
    }
}

/// Annex-B (start codes) to the hub's form: each NAL with a 4-byte length.
pub fn annex_b_to_avcc(data: &[u8]) -> (Vec<u8>, Vec<Bytes>) {
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut nals = Vec::new();
    for nal in crate::h264::split_annex_b(data) {
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
        nals.push(Bytes::copy_from_slice(nal));
    }
    (out, nals)
}

/// The hub's form (4-byte lengths) to Annex-B for the converter.
pub fn avcc_to_annex_b(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    for nal in crate::rtp::nal_units(data) {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    out
}

/// Turns a track's wrapping 32-bit RTP time into a steadily growing count.
#[derive(Debug, Default, Clone, Copy)]
pub struct Unwrap {
    last: Option<(u32, u64)>,
}

impl Unwrap {
    pub fn get(&mut self, ts: u32) -> u64 {
        let out = match self.last {
            None => ts as u64 + (1 << 32),
            Some((prev, at)) => {
                let d = ts.wrapping_sub(prev) as i32 as i64;
                (at as i64 + d).max(0) as u64
            }
        };
        self.last = Some((ts, out));
        out
    }
    /// The same mapping without moving forward (for sender reports).
    pub fn peek(&self, ts: u32) -> u64 {
        match self.last {
            None => ts as u64 + (1 << 32),
            Some((prev, at)) => (at as i64 + ts.wrapping_sub(prev) as i32 as i64).max(0) as u64,
        }
    }
}

/// Picture width and height from a key frame's SPS (hub form), when it has one.
pub fn size_of(codec: Codec, frame: &[u8]) -> Option<(u32, u32)> {
    for nal in crate::rtp::nal_units(frame) {
        match codec {
            Codec::H264 if nal.first().map(|b| b & 0x1f) == Some(7) => {
                return crate::h264::sps_size(nal);
            }
            Codec::H265 if nal.first().map(|b| (b >> 1) & 0x3f) == Some(33) => {
                return crate::h264::h265_sps_size(nal);
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(media: &str, codec: Codec, rtpmap: &str, rate: u32) -> Track {
        Track { media: media.into(), codec, payload_type: 96, clock_rate: rate, rtpmap: Some(rtpmap.into()), fmtp: None }
    }

    #[test]
    fn adaptive_always_converts_and_keeps_the_rate_out_of_the_name() {
        let info = StreamInfo { tracks: vec![track("video", Codec::H264, "H264/90000", 90000)] };
        let m = Measured { height: Some(360), video_kbps: Some(300) };
        // As the camera sends it, it would fit: without abr it is copied.
        let plain = Want::parse("h264.720p.1000k").unwrap();
        assert!(!plan(&info, &plain, m).changes());
        let abr = Want::parse("h264.720p.299k.abr").unwrap();
        assert!(abr.adaptive);
        let p = plan(&info, &abr, m);
        let Step::Video { kbps, max_height, .. } = &p.steps[0] else { panic!("{p:?}") };
        assert_eq!((*kbps, *max_height), (299, None), "first rate = the ask; 360p source is not scaled");
        let c = canonical(&p, &abr);
        assert_eq!(c.spec(), "h264.abr", "no rate in the name");
        assert_eq!(Want::parse(&c.spec()).unwrap(), c);
        // 1440p source, 720p ask: scaled, still no rate in the name.
        let m = Measured { height: Some(1440), video_kbps: Some(2500) };
        let c = canonical(&plan(&info, &abr, m), &abr);
        assert_eq!(c.spec(), "h264.720p.abr");
        assert_eq!(Want::from_query("height=720&kbps=300&abr=1").unwrap().unwrap().spec(), "720p.300k.abr");
    }

    #[test]
    fn spec_round_trip() {
        for s in ["h265", "h264+h265.720p.1500k.aac", "noaudio", "opus+pcmu", "h264.opus"] {
            assert_eq!(Want::parse(s).unwrap().spec(), s);
        }
        assert_eq!(Want::parse("hevc.G711").unwrap().spec(), "h265.pcmu+pcma");
        assert!(Want::parse("vp9").is_err());
        assert!(Want::parse("5p").is_err());
        assert!(Want::parse("").unwrap().is_any());
    }

    #[test]
    fn query_form() {
        let w = Want::from_query("client=ab&video=h265&height=720&audio=aac").unwrap().unwrap();
        assert_eq!(w.spec(), "h265.720p.aac");
        assert!(Want::from_query("client=ab").is_none());
        assert_eq!(Want::from_query("video=h265/trackID=0").unwrap().unwrap().spec(), "h265");
    }

    #[test]
    fn passes_through_what_fits() {
        let info = StreamInfo {
            tracks: vec![track("video", Codec::H265, "H265/90000", 90000), track("audio", Codec::Aac, "MPEG4-GENERIC/16000/1", 16000)],
        };
        let p = plan(&info, &Want::parse("h265").unwrap(), Measured::default());
        assert!(!p.changes());
        let p = plan(&info, &Want::parse("h264").unwrap(), Measured { height: Some(1440), video_kbps: Some(2000) });
        assert!(matches!(p.steps[0], Step::Video { to: VideoCodec::H264, kbps: 3000, .. }));
        let info264 = StreamInfo { tracks: vec![track("video", Codec::H264, "H264/90000", 90000)] };
        let p265 = plan(&info264, &Want::parse("h265").unwrap(), Measured { height: Some(1440), video_kbps: Some(2000) });
        assert!(matches!(p265.steps[0], Step::Video { to: VideoCodec::H265, kbps: 2000, .. }));
        assert_eq!(p.steps[1], Step::Copy);
        let p = plan(&info, &Want::parse("opus").unwrap(), Measured::default());
        assert_eq!(p.steps[0], Step::Copy);
        assert!(matches!(p.steps[1], Step::Audio { to: AudioCodec::Opus, rate: 48000, .. }));
    }

    #[test]
    fn caps_size_and_rate() {
        let info = StreamInfo { tracks: vec![track("video", Codec::H264, "H264/90000", 90000)] };
        let m = Measured { height: Some(1440), video_kbps: Some(2500) };
        let p = plan(&info, &Want::parse("720p").unwrap(), m);
        assert!(matches!(p.steps[0], Step::Video { to: VideoCodec::H264, max_height: Some(720), .. }));
        let p = plan(&info, &Want::parse("1440p").unwrap(), m);
        assert_eq!(p.steps[0], Step::Copy);
        let p = plan(&info, &Want::parse("1000k").unwrap(), m);
        assert!(matches!(p.steps[0], Step::Video { kbps: 1000, max_height: None, .. }));
        let p = plan(&info, &Want::parse("2400k").unwrap(), m);
        assert_eq!(p.steps[0], Step::Copy, "within 10 %");
    }

    #[test]
    fn audio_rules() {
        let info = StreamInfo { tracks: vec![track("audio", Codec::Passthrough, "PCMA/8000", 8000)] };
        let p = plan(&info, &Want::parse("g711").unwrap(), Measured::default());
        assert_eq!(p.steps[0], Step::Copy);
        let p = plan(&info, &Want::parse("aac").unwrap(), Measured::default());
        assert!(matches!(p.steps[0], Step::Audio { to: AudioCodec::Aac, rate: 16000, channels: 1, .. }));
        let p = plan(&info, &Want::parse("noaudio").unwrap(), Measured::default());
        assert!(matches!(p.steps[0], Step::Drop { .. }));
        let g722 = StreamInfo { tracks: vec![track("audio", Codec::Passthrough, "G722/8000", 8000)] };
        assert!(matches!(plan(&g722, &Want::parse("aac").unwrap(), Measured::default()).steps[0], Step::Drop { .. }));
    }

    #[test]
    fn same_work_same_conversion() {
        let info = StreamInfo {
            tracks: vec![track("video", Codec::H265, "H265/90000", 90000), track("audio", Codec::Aac, "MPEG4-GENERIC/16000/1", 16000)],
        };
        let m = Measured { height: Some(1440), video_kbps: Some(2000) };
        let hls = Want::parse("h264.aac").unwrap();
        let player = Want::parse("h264").unwrap();
        let a = canonical(&plan(&info, &hls, m), &hls);
        let b = canonical(&plan(&info, &player, m), &player);
        assert_eq!(a, b);
        assert_eq!(a.spec(), "h264");
        let c = Want::parse("h264+h265.720p.opus").unwrap();
        assert_eq!(canonical(&plan(&info, &c, m), &c).spec(), "h265.720p.opus");
    }

    #[test]
    fn merge_prefers_owner_within_output() {
        let hls = Want { video: vec![VideoCodec::H264], audio: vec![AudioCodec::Aac], ..Default::default() };
        let owner = Want::parse("h265.720p").unwrap();
        let m = Want::merge(&hls, &owner);
        assert_eq!(m.spec(), "h264.720p.aac");
        let webrtc = Want::parse("h264+h265.opus+pcmu+pcma").unwrap();
        assert_eq!(Want::merge(&webrtc, &Want::parse("h265").unwrap()).spec(), "h265.opus+pcmu+pcma");
    }

    #[test]
    fn annex_b_round_trip() {
        let avcc = [0, 0, 0, 2, 0x67, 1, 0, 0, 0, 3, 0x65, 0, 9];
        let ab = avcc_to_annex_b(&avcc);
        let (back, nals) = annex_b_to_avcc(&ab);
        assert_eq!(back, avcc);
        assert_eq!(nals.len(), 2);
        // 3-byte start codes and a trailing zero before a 4-byte one
        let (back, _) = annex_b_to_avcc(&[0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x65, 7]);
        assert_eq!(back, [0, 0, 0, 2, 0x67, 1, 0, 0, 0, 2, 0x65, 7]);
    }

    #[test]
    fn unwrap_grows() {
        let mut u = Unwrap::default();
        let a = u.get(u32::MAX - 10);
        let b = u.get(5);
        assert_eq!(b - a, 16);
        assert_eq!(u.peek(10), b + 5);
        assert!(u.peek(0) < b);
    }

    #[test]
    fn video_track_from_params() {
        let sps = Bytes::from_static(&[0x67, 0x64, 0x00, 0x28, 0xac]);
        let pps = Bytes::from_static(&[0x68, 0xee]);
        let src = track("video", Codec::H265, "H265/90000", 90000);
        let t = video_track(&src, VideoCodec::H264, &[sps, pps]);
        let f = t.fmtp.unwrap();
        assert!(f.contains("profile-level-id=640028"), "{f}");
        assert!(f.contains("sprop-parameter-sets=Z2QAKKw=,aO4="), "{f}");
    }
}
