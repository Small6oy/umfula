//! Video conversion on the GPU, in Rust: decode (cros-codecs) -> scale or copy (video processing)
//! -> encode (cros-codecs for H.264, `hevc.rs` for H.265). Pictures never leave the GPU; the only C
//! is libva and the GPU driver behind it.
//!
//! Key frames follow the input: a picture that was a key frame in the input is encoded as an IDR,
//! and the encoder adds none of its own, so the converted stream has the camera's
//! group-of-pictures layout. Timestamps pass through (90 kHz). No B-frames, so packets come out
//! in input order. The colour range and description of the input go into the output's SPS.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::Cursor;
use std::rc::Rc;
use std::sync::mpsc::Receiver;

use cros_codecs::backend::vaapi::decoder::{VaapiBackend as DecBackend, VaapiDecodedHandle};
use cros_codecs::backend::vaapi::encoder::VaapiBackend as EncBackend;
use cros_codecs::decoder::stateless::{DecodeError, PoolLayer, StatelessDecoder, StatelessVideoDecoder};
use cros_codecs::decoder::{BlockingMode, DecodedHandle, DecoderEvent};
use cros_codecs::encoder::stateless::StatelessEncoder;
use cros_codecs::encoder::{FrameMetadata, PredictionStructure, RateControl, Tunings, VideoEncoder};
use cros_codecs::{DecodedFormat, FrameLayout, PlaneLayout, Resolution};
use libva::Display;
use libva::bindings as va;

use crate::{Frame, Out, TrackSpec};

/// How the picture's values map to colours, from the input's SPS.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoSignal {
    pub full_range: bool,
    /// Colour primaries, transfer characteristics, matrix coefficients.
    pub colour: Option<(u8, u8, u8)>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Codec {
    H264,
    H265,
}

impl Codec {
    fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "h264" => Some(Codec::H264),
            "h265" | "hevc" => Some(Codec::H265),
            _ => None,
        }
    }

    fn key_nal(self, nal: &[u8]) -> bool {
        match self {
            Codec::H264 => nal.first().is_some_and(|b| b & 0x1f == 5),
            Codec::H265 => nal.first().is_some_and(|b| (16..=21).contains(&(b >> 1 & 0x3f))),
        }
    }

    fn parameter_set(self, nal: &[u8]) -> bool {
        match self {
            Codec::H264 => nal.first().is_some_and(|b| matches!(b & 0x1f, 7 | 8)),
            Codec::H265 => nal.first().is_some_and(|b| matches!(b >> 1 & 0x3f, 32..=34)),
        }
    }
}

/// The NAL units of an Annex-B access unit, without start codes.
pub fn nal_units(au: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 2 < au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (k, &s) in starts.iter().enumerate() {
        let mut end = starts.get(k + 1).map(|n| n - 3).unwrap_or(au.len());
        while end > s && au[end - 1] == 0 {
            end -= 1;
        }
        if end > s {
            out.push(&au[s..end]);
        }
    }
    out
}

/// The colour range and description in an access unit's SPS, when it has one.
fn video_signal(codec: Codec, au: &[u8]) -> Option<VideoSignal> {
    let mut cursor = Cursor::new(au);
    match codec {
        Codec::H264 => {
            use cros_codecs::codec::h264::parser::{Nalu, NaluType, Parser};
            let mut parser = Parser::default();
            while let Ok(n) = Nalu::next(&mut cursor) {
                if n.header.type_ == NaluType::Sps {
                    let sps = parser.parse_sps(&n).ok()?;
                    let v = &sps.vui_parameters;
                    if !sps.vui_parameters_present_flag || !v.video_signal_type_present_flag {
                        return Some(VideoSignal::default());
                    }
                    let colour = v.colour_description_present_flag.then_some((v.colour_primaries, v.transfer_characteristics, v.matrix_coefficients));
                    return Some(VideoSignal { full_range: v.video_full_range_flag, colour });
                }
            }
            None
        }
        Codec::H265 => {
            use cros_codecs::codec::h265::parser::{Nalu, NaluType, Parser};
            let mut parser = Parser::default();
            while let Ok(n) = Nalu::next(&mut cursor) {
                if n.header.type_ == NaluType::SpsNut {
                    let sps = parser.parse_sps(&n).ok()?;
                    let v = &sps.vui_parameters;
                    if !sps.vui_parameters_present_flag || !v.video_signal_type_present_flag {
                        return Some(VideoSignal::default());
                    }
                    let colour = v.colour_description_present_flag.then_some((v.colour_primaries as u8, v.transfer_characteristics as u8, v.matrix_coeffs as u8));
                    return Some(VideoSignal { full_range: v.video_full_range_flag, colour });
                }
            }
            None
        }
    }
}

type Handle = Rc<RefCell<VaapiDecodedHandle<()>>>;
type H264Dec = StatelessDecoder<cros_codecs::decoder::stateless::h264::H264, DecBackend<()>>;
type H265Dec = StatelessDecoder<cros_codecs::decoder::stateless::h265::H265, DecBackend<()>>;
type H264Enc = StatelessEncoder<cros_codecs::encoder::h264::H264, Rc<libva::Surface<()>>, EncBackend<(), Rc<libva::Surface<()>>>>;

enum Decoder {
    H264(H264Dec),
    H265(H265Dec),
}

macro_rules! each {
    ($d:expr, $x:ident => $e:expr) => {
        match $d {
            Decoder::H264($x) => $e,
            Decoder::H265($x) => $e,
        }
    };
}

/// Decoder events: pictures to pass on, and new formats to give surfaces to.
fn events<D>(dec: &mut D, ready: &mut Vec<Handle>) -> anyhow::Result<()>
where
    D: StatelessVideoDecoder<Handle = Handle>,
{
    while let Some(ev) = dec.next_event() {
        match ev {
            DecoderEvent::FrameReady(h) => ready.push(h),
            DecoderEvent::FormatChanged(mut f) => {
                f.try_format(DecodedFormat::NV12)?;
                let need = f.stream_info().min_num_frames + 4;
                for pool in f.frame_pool(PoolLayer::All) {
                    let have = pool.num_managed_frames();
                    if have < need {
                        pool.add_frames(vec![(); need - have]).map_err(|e| anyhow::anyhow!("adding decoder surfaces: {e}"))?;
                    }
                }
            }
        }
    }
    Ok(())
}

enum Encoder {
    H264(Box<H264Enc>, FrameLayout),
    H265(crate::hevc::Encoder),
}

struct Pipeline<'a> {
    id: u8,
    out: &'a Out,
    display: Rc<Display>,
    in_codec: Codec,
    out_codec: Codec,
    kbps: u32,
    /// The frame rate the encoder was opened with.
    fps: u32,
    max_height: Option<u32>,
    /// 90 kHz ticks between kept pictures (from max_fps), and when the next one is due.
    step: Option<u64>,
    next_due: Option<u64>,
    decoder: Decoder,
    signal: VideoSignal,
    /// Input key flags by timestamp, until their picture comes out of the decoder.
    keys: VecDeque<(u64, bool)>,
    vpp: Option<crate::vpp::Vpp>,
    /// Output size: visible, then coded.
    size: Option<(u32, u32, u32, u32)>,
    surfaces: Vec<Rc<libva::Surface<()>>>,
    next: usize,
    /// Pictures waiting for the encoder to open (it needs the frame rate: the first two).
    held: Vec<(u64, bool, Rc<libva::Surface<()>>)>,
    encoder: Option<Encoder>,
    /// The last parameter sets the encoder wrote, put in front of a key frame that has none.
    params: Vec<u8>,
}

pub fn run(device: &str, t: &TrackSpec, rx: Receiver<Frame>, out: &Out) {
    let id = t.id;
    let Some(in_codec) = Codec::parse(&t.input.codec) else { out.fatal(1, &format!("video track {id}: cannot decode {:?}", t.input.codec)) };
    let Some(out_codec) = Codec::parse(&t.output.codec) else { out.fatal(1, &format!("video track {id}: cannot encode {:?}", t.output.codec)) };
    let Some(kbps) = t.output.bitrate_kbps.filter(|k| *k > 0) else { out.fatal(1, &format!("video track {id}: bitrate_kbps missing")) };
    let display = match Display::open_drm_display(device) {
        Ok(d) => d,
        Err(e) => out.fatal(2, &format!("no VA-API hardware encoder: cannot open {device}: {e}")),
    };
    if let Err(e) = supported(&display, in_codec, out_codec) {
        out.fatal(2, &format!("no VA-API hardware encoder: {e}"));
    }
    let decoder = match in_codec {
        Codec::H264 => H264Dec::new_vaapi::<()>(display.clone(), BlockingMode::Blocking).map(Decoder::H264),
        Codec::H265 => H265Dec::new_vaapi::<()>(display.clone(), BlockingMode::Blocking).map(Decoder::H265),
    };
    let decoder = match decoder {
        Ok(d) => d,
        Err(e) => out.fatal(2, &format!("video track {id}: decoder: {e}")),
    };
    let mut p = Pipeline {
        id,
        out,
        display,
        in_codec,
        out_codec,
        kbps,
        fps: 25,
        max_height: t.output.max_height,
        step: t.output.max_fps.filter(|f| *f > 0).map(|f| 90_000 / f as u64),
        next_due: None,
        decoder,
        signal: VideoSignal::default(),
        keys: VecDeque::new(),
        vpp: None,
        size: None,
        surfaces: Vec::new(),
        next: 0,
        held: Vec::new(),
        encoder: None,
        params: Vec::new(),
    };
    let mut started = false;
    let mut have_signal = false;
    for f in rx.iter() {
        if f.control {
            if let Ok(b) = <[u8; 4]>::try_from(&f.data[..]) {
                p.set_kbps(u32::from_le_bytes(b));
            }
            continue;
        }
        if !started {
            if !f.key {
                continue; // wait for the first key frame
            }
            started = true;
        }
        if f.key && !have_signal && let Some(s) = video_signal(in_codec, &f.data) {
            p.signal = s;
            have_signal = true;
        }
        if let Err(e) = p.decode(&f) {
            // A broken frame: start again at the next key frame.
            out.note(&format!("video track {id}: frame not decoded: {e:#}"));
            started = false;
        }
    }
    if let Err(e) = p.finish() {
        out.note(&format!("video track {id}: at the end: {e:#}"));
    }
}

/// The GPU can decode the input and encode the output.
fn supported(display: &Display, input: Codec, output: Codec) -> anyhow::Result<()> {
    let profile = |c: Codec| match c {
        Codec::H264 => va::VAProfile::VAProfileH264High,
        Codec::H265 => va::VAProfile::VAProfileHEVCMain,
    };
    let has = |c: Codec, entry: u32| display.query_config_entrypoints(profile(c)).map(|e| e.contains(&entry)).unwrap_or(false);
    anyhow::ensure!(has(input, va::VAEntrypoint::VAEntrypointVLD), "{input:?} decoding not supported");
    anyhow::ensure!(has(output, va::VAEntrypoint::VAEntrypointEncSlice), "{output:?} encoding not supported");
    Ok(())
}

impl Pipeline<'_> {
    fn decode(&mut self, f: &Frame) -> anyhow::Result<()> {
        self.keys.push_back((f.pts, f.key));
        if self.keys.len() > 64 {
            self.keys.pop_front();
        }
        let mut rest = &f.data[..];
        let mut ready = Vec::new();
        let mut spins = 0;
        while !rest.is_empty() {
            spins += 1;
            anyhow::ensure!(spins < 1000, "the decoder does not take the frame");
            let r = each!(&mut self.decoder, d => d.decode(f.pts, rest));
            match r {
                Ok(used) => rest = &rest[used..],
                Err(DecodeError::CheckEvents) | Err(DecodeError::NotEnoughOutputBuffers(_)) => {}
                Err(e) => anyhow::bail!("{e}"),
            }
            each!(&mut self.decoder, d => events(d, &mut ready))?;
            for h in ready.drain(..) {
                self.picture(h)?;
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> anyhow::Result<()> {
        let mut ready = Vec::new();
        each!(&mut self.decoder, d => d.flush())?;
        each!(&mut self.decoder, d => events(d, &mut ready))?;
        for h in ready {
            self.picture(h)?;
        }
        // Fewer than two pictures: open with a guessed frame rate.
        if self.encoder.is_none() && !self.held.is_empty() {
            self.open_encoder(25)?;
        }
        let held = std::mem::take(&mut self.held);
        for (pts, key, s) in held {
            self.encode(pts, key, s)?;
        }
        if let Some(Encoder::H264(enc, _)) = self.encoder.as_mut() {
            enc.drain()?;
        }
        self.collect()
    }

    /// A free output surface (one the encoder is not holding).
    fn surface(&mut self) -> anyhow::Result<Rc<libva::Surface<()>>> {
        for _ in 0..10_000 {
            for _ in 0..self.surfaces.len() {
                let s = &self.surfaces[self.next % self.surfaces.len()];
                self.next += 1;
                if Rc::strong_count(s) == 1 {
                    return Ok(s.clone());
                }
            }
            // All taken: let the encoder finish one.
            self.collect()?;
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        anyhow::bail!("no free surface")
    }

    fn picture(&mut self, h: Handle) -> anyhow::Result<()> {
        h.sync()?;
        let pts = h.timestamp();
        let mut key = false;
        while let Some(&(p, k)) = self.keys.front() {
            if p > pts {
                break;
            }
            self.keys.pop_front();
            if p == pts {
                key = k;
            }
        }
        if let Some(step) = self.step {
            // Too soon after the last kept picture: drop it (its surface goes back to the decoder).
            if !key && self.next_due.is_some_and(|due| pts + step / 4 < due) {
                return Ok(());
            }
            let due = self.next_due.unwrap_or(pts);
            self.next_due = Some(due.max(pts.saturating_sub(step / 2)) + step);
        }
        let disp = h.display_resolution();
        if self.size.is_none() {
            let th = match self.max_height {
                Some(m) if m < disp.height => m & !1,
                _ => disp.height,
            };
            let tw = if th == disp.height { disp.width } else { ((disp.width as u64 * th as u64 / disp.height as u64) as u32 + 1) & !1 };
            let (cw, ch) = (tw.div_ceil(16) * 16, th.div_ceil(16) * 16);
            self.surfaces = self
                .display
                .create_surfaces(va::constants::VA_RT_FORMAT_YUV420, Some(va::constants::VA_FOURCC_NV12), cw, ch, Some(libva::UsageHint::USAGE_HINT_ENCODER), vec![(); 8])?
                .into_iter()
                .map(Rc::new)
                .collect();
            self.vpp = Some(crate::vpp::Vpp::new(&self.display, cw, ch)?);
            // Only now: a failed set-up must not leave a size behind that makes the next picture skip it.
            self.size = Some((tw, th, cw, ch));
            if (tw, th) != (disp.width, disp.height) {
                self.out.note(&format!("video track {}: scaling {}x{} -> {tw}x{th} on the GPU", self.id, disp.width, disp.height));
            }
        }
        let (tw, th, _, _) = self.size.unwrap();
        let dst = self.surface()?;
        let src = h.borrow().surface().id();
        self.vpp.as_ref().unwrap().run(src, disp.width, disp.height, dst.id(), tw, th)?;
        drop(h);
        if self.encoder.is_none() {
            // Hold pictures until two timestamps give the frame rate.
            self.held.push((pts, key, dst));
            if self.held.len() < 2 {
                return Ok(());
            }
            let gap = self.held[1].0.saturating_sub(self.held[0].0).max(1);
            let fps = ((90_000 + gap / 2) / gap).clamp(1, 120) as u32;
            let fps = self.step.map_or(fps, |s| fps.min((90_000 / s) as u32));
            self.open_encoder(fps)?;
            for (pts, key, s) in std::mem::take(&mut self.held) {
                self.encode(pts, key, s)?;
            }
            return Ok(());
        }
        self.encode(pts, key, dst)
    }

    /// A new bitrate while running: the encoder takes it from the next picture (VBR, peak 1.5x).
    fn set_kbps(&mut self, kbps: u32) {
        if kbps == 0 || kbps == self.kbps {
            return;
        }
        let from = self.kbps;
        self.kbps = kbps;
        let res = match self.encoder.as_mut() {
            // Not open yet: it opens at the new rate.
            None => Ok(()),
            Some(Encoder::H264(enc, _)) => enc
                .tune(Tunings {
                    rate_control: RateControl::VariableBitrate { target: kbps as u64 * 1000, max: kbps as u64 * 1500 },
                    framerate: self.fps,
                    min_quality: 10,
                    max_quality: 51,
                })
                .map_err(|e| anyhow::anyhow!("{e:?}")),
            Some(Encoder::H265(enc)) => {
                enc.set_kbps(kbps);
                Ok(())
            }
        };
        match res {
            Ok(()) => self.out.note(&format!("video track {}: bitrate {from} -> {kbps} kbit/s", self.id)),
            Err(e) => self.out.note(&format!("video track {}: bitrate change to {kbps} kbit/s refused: {e:#}", self.id)),
        }
    }

    fn open_encoder(&mut self, fps: u32) -> anyhow::Result<()> {
        self.fps = fps;
        let (tw, th, cw, ch) = self.size.unwrap();
        self.encoder = Some(match self.out_codec {
            Codec::H264 => {
                let config = cros_codecs::encoder::h264::EncoderConfig {
                    resolution: Resolution { width: tw, height: th },
                    profile: cros_codecs::codec::h264::parser::Profile::High,
                    level: if tw * th <= 1920 * 1088 { cros_codecs::codec::h264::parser::Level::L4_1 } else { cros_codecs::codec::h264::parser::Level::L5_1 },
                    // Key frames come from the input; the encoder adds one only after 32768 pictures.
                    pred_structure: PredictionStructure::LowDelay { limit: 32768 },
                    initial_tunings: Tunings {
                        rate_control: RateControl::VariableBitrate { target: self.kbps as u64 * 1000, max: self.kbps as u64 * 1500 },
                        framerate: fps,
                        min_quality: 10,
                        max_quality: 51,
                    },
                    video_signal: Some((self.signal.full_range, self.signal.colour)),
                };
                let coded = Resolution { width: cw, height: ch };
                let fourcc = cros_codecs::Fourcc::from(b"NV12");
                let enc = H264Enc::new_vaapi(self.display.clone(), config, fourcc, coded, false, BlockingMode::Blocking).map_err(|e| anyhow::anyhow!("H.264 encoder: {e:?}"))?;
                let layout = FrameLayout {
                    format: (fourcc, 0),
                    size: coded,
                    planes: vec![PlaneLayout { buffer_index: 0, offset: 0, stride: cw as usize }, PlaneLayout { buffer_index: 0, offset: (cw * ch) as usize, stride: cw as usize }],
                };
                Encoder::H264(Box::new(enc), layout)
            }
            Codec::H265 => {
                let params = crate::hevc::Params { width: tw, height: th, coded_width: cw, coded_height: ch, fps, signal: self.signal.clone() };
                Encoder::H265(crate::hevc::Encoder::new(&self.display, params, self.kbps)?)
            }
        });
        self.out.note(&format!(
            "video track {}: {:?} {tw}x{th} at {fps} fps, {} kbit/s (VBR, at most {}), {}",
            self.id,
            self.out_codec,
            self.kbps,
            self.kbps * 3 / 2,
            if self.signal.full_range { "full range" } else { "limited range" }
        ));
        Ok(())
    }

    fn encode(&mut self, pts: u64, key: bool, s: Rc<libva::Surface<()>>) -> anyhow::Result<()> {
        match self.encoder.as_mut().unwrap() {
            Encoder::H264(enc, layout) => {
                enc.encode(FrameMetadata { timestamp: pts, layout: layout.clone(), force_keyframe: key }, s).map_err(|e| anyhow::anyhow!("encode: {e:?}"))?;
                self.collect()
            }
            Encoder::H265(enc) => {
                let au = enc.encode(s, key)?;
                self.emit(pts, au);
                Ok(())
            }
        }
    }

    /// Everything the H.264 encoder has finished.
    fn collect(&mut self) -> anyhow::Result<()> {
        let mut done = Vec::new();
        if let Some(Encoder::H264(enc, _)) = self.encoder.as_mut() {
            while let Some(b) = enc.poll().map_err(|e| anyhow::anyhow!("encode: {e:?}"))? {
                done.push((b.metadata.timestamp, b.bitstream));
            }
        }
        for (pts, au) in done {
            self.emit(pts, au);
        }
        Ok(())
    }

    /// Sends an access unit: parameter sets in front of every key frame.
    fn emit(&mut self, pts: u64, au: Vec<u8>) {
        let nals = nal_units(&au);
        let key = nals.iter().any(|n| self.out_codec.key_nal(n));
        let has_params = nals.iter().any(|n| self.out_codec.parameter_set(n));
        if has_params {
            let mut ps = Vec::new();
            for n in nals.iter().filter(|n| self.out_codec.parameter_set(n)) {
                ps.extend_from_slice(&[0, 0, 0, 1]);
                ps.extend_from_slice(n);
            }
            self.params = ps;
        }
        if key && !has_params && !self.params.is_empty() {
            let mut with = self.params.clone();
            with.extend_from_slice(&au);
            self.out.packet(self.id, true, pts, &with);
            return;
        }
        self.out.packet(self.id, key, pts, &au);
        let _ = self.in_codec;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nal_units_split() {
        let au = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9, 9, 0];
        let n = nal_units(&au);
        assert_eq!(n, vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 9, 9][..]]);
        assert!(Codec::H264.key_nal(n[2]));
        assert!(Codec::H264.parameter_set(n[0]));
        // H.265: IDR_W_RADL (19), VPS (32)
        assert!(Codec::H265.key_nal(&[19 << 1, 1]));
        assert!(Codec::H265.parameter_set(&[32 << 1, 1]));
        assert!(!Codec::H265.key_nal(&[1 << 1, 1]));
    }

    /// The camera's SPS (Thingino T41, full range, BT.709 primaries).
    #[test]
    fn reads_the_colour_range() {
        assert_eq!(video_signal(Codec::H264, &[0, 0, 0, 1, 0x65, 1]), None);
    }
}
