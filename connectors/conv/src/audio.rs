//! Audio conversion, all Rust: decode (AAC-LC with syom, Opus with rusty-opus, G.711 by table, L16 as it is), mix to the
//! output's channel count, resample with rubato, encode (AAC-LC with syom, Opus with rusty-opus, G.711).
//!
//! Output timestamps are in the output clock: the first input timestamp scaled to the output rate (less the
//! encoder's delay), then advanced by the samples each packet carries. A gap or jump in the input (over 200 ms) starts again
//! from the new timestamp.

use std::sync::mpsc::Receiver;

use audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};

use crate::{Frame, Out, TrackSpec};

enum Decoder {
    Aac(syom::Decoder),
    Opus(rusty_opus::OpusDecoder, Vec<f32>),
    Alaw,
    Ulaw,
    /// Uncompressed 16-bit big-endian samples, interleaved (RFC 3551 L16).
    L16,
}

enum Encoder {
    Aac(syom::Encoder),
    Opus(rusty_opus::OpusEncoder, Vec<u8>),
    Alaw,
    Ulaw,
}

pub fn run(t: &TrackSpec, rx: Receiver<Frame>, out: &Out) {
    let id = t.id;
    let fail = |msg: String| -> ! { out.fatal(1, &format!("audio track {id}: {msg}")) };

    let in_codec = t.input.codec.to_ascii_lowercase();
    let out_codec = t.output.codec.to_ascii_lowercase();
    let in_ch = t.input.channels.unwrap_or(1).clamp(1, 2) as usize;
    let in_rate = match in_codec.as_str() {
        "opus" => 48_000,
        "pcma" | "pcmu" => t.input.rate.unwrap_or(8000),
        "l16" => t.input.rate.unwrap_or(44_100),
        _ => t.input.rate.unwrap_or(0),
    };
    if in_rate == 0 {
        fail("input rate missing".into());
    }
    let out_ch = t.output.channels.unwrap_or(1).clamp(1, 2) as usize;
    let out_rate = match out_codec.as_str() {
        "opus" => 48_000,
        "pcma" | "pcmu" => 8000,
        _ => t.output.rate.unwrap_or(in_rate.max(16_000)),
    };

    let mut dec = match in_codec.as_str() {
        "aac" => {
            let Some(asc) = t.input.config.as_deref().and_then(unhex) else {
                fail("AAC input without a config".into())
            };
            match syom::Decoder::from_asc(&asc, syom::DecodeOptions::audio()) {
                Ok(d) => Decoder::Aac(d),
                Err(e) => fail(format!("AAC config {:?}: {e}", t.input.config)),
            }
        }
        "opus" => match rusty_opus::OpusDecoder::new(48_000, in_ch) {
            Ok(d) => Decoder::Opus(d, vec![0.0; 5760 * in_ch]),
            Err(e) => fail(format!("Opus decoder: {e}")),
        },
        "pcma" => Decoder::Alaw,
        "pcmu" => Decoder::Ulaw,
        "l16" => Decoder::L16,
        c => fail(format!("cannot decode {c:?}")),
    };

    let kbps = t.output.bitrate_kbps;
    let mut enc = match out_codec.as_str() {
        "aac" => {
            let opts = syom::EncodeOptions::raw().with_bitrate_bps(kbps.unwrap_or(if out_ch == 1 { 48 } else { 96 }) * 1000);
            match syom::Encoder::new(out_rate, out_ch, &opts) {
                Ok(e) => {
                    out.config(id, e.asc());
                    Encoder::Aac(e)
                }
                Err(e) => fail(format!("AAC encoder at {out_rate} Hz: {e}")),
            }
        }
        "opus" => match rusty_opus::OpusEncoder::new(48_000, out_ch, rusty_opus::Application::Voip) {
            Ok(mut e) => {
                e.bitrate_bps = (kbps.unwrap_or(32) * 1000) as i32;
                Encoder::Opus(e, vec![0u8; 4000])
            }
            Err(e) => fail(format!("Opus encoder: {e}")),
        },
        "pcma" => Encoder::Alaw,
        "pcmu" => Encoder::Ulaw,
        c => fail(format!("cannot encode {c:?}")),
    };
    // Samples per output packet (per channel), and the encoder's own delay: the samples it puts out before the
    // first input sample (AAC-LC priming 1024; Opus look-ahead 6.5 ms = 312 at 48 kHz). Timestamps start that
    // much earlier, so the sound stays in step with the picture.
    let (frame_len, delay) = match &enc {
        Encoder::Aac(_) => (1024, 1024),
        Encoder::Opus(..) => (960, 312),
        _ => ((out_rate / 50) as usize, 0),
    };

    let mut rs = Resample::new(in_rate, out_rate, out_ch).unwrap_or_else(|e| fail(e));
    // Interleaved samples at the output rate and channel count, waiting for the encoder.
    let mut fifo: Vec<f32> = Vec::new();
    let mut next_in: Option<u64> = None;
    let mut out_pts: u64 = 0;
    let mut pcm: Vec<f32> = Vec::new(); // interleaved, input rate, output channels
    let mut au = Vec::new();

    let mut encode = |fifo: &mut Vec<f32>, out_pts: &mut u64, flush: bool, enc: &mut Encoder| {
        while fifo.len() >= frame_len * out_ch || (flush && !fifo.is_empty()) {
            let n = (fifo.len() / out_ch).min(frame_len);
            let mut chunk: Vec<f32> = fifo.drain(..n * out_ch).collect();
            chunk.resize(frame_len * out_ch, 0.0);
            for s in chunk.iter_mut() {
                *s = s.clamp(-1.0, 1.0);
            }
            match enc {
                Encoder::Aac(e) => {
                    let planes: Vec<Vec<f32>> = (0..out_ch).map(|c| chunk.iter().skip(c).step_by(out_ch).copied().collect()).collect();
                    let refs: Vec<&[f32]> = planes.iter().map(Vec::as_slice).collect();
                    let r = e.feed(&refs, |f| {
                        au.push((f.samples, f.payload.to_vec()));
                        Ok(())
                    });
                    if let Err(err) = r {
                        out.fatal(1, &format!("audio track {id}: AAC encode: {err}"));
                    }
                    for (samples, p) in au.drain(..) {
                        out.packet(id, false, *out_pts, &p);
                        *out_pts += samples as u64;
                    }
                }
                Encoder::Opus(e, buf) => match e.encode(&chunk, frame_len, buf) {
                    Ok(len) => {
                        out.packet(id, false, *out_pts, &buf[..len]);
                        *out_pts += frame_len as u64;
                    }
                    Err(err) => out.fatal(1, &format!("audio track {id}: Opus encode: {err}")),
                },
                Encoder::Alaw | Encoder::Ulaw => {
                    let alaw = matches!(enc, Encoder::Alaw);
                    // G.711 is mono.
                    let bytes: Vec<u8> = chunk[..n * out_ch]
                        .chunks(out_ch)
                        .map(|s| {
                            let v = (s.iter().sum::<f32>() / out_ch as f32 * 32767.0) as i16;
                            if alaw { linear_to_alaw(v) } else { linear_to_ulaw(v) }
                        })
                        .collect();
                    out.packet(id, false, *out_pts, &bytes);
                    *out_pts += n as u64;
                }
            }
        }
    };

    for f in rx.iter() {
        // Decode into `pcm` (interleaved, output channel count, input rate).
        pcm.clear();
        let push = |planes: &[&[f32]], samples: usize, pcm: &mut Vec<f32>| mix(planes, samples, out_ch, pcm);
        match &mut dec {
            Decoder::Aac(d) => {
                let r = d.decode_au(&f.data, |fr| {
                    push(fr.planar, fr.samples, &mut pcm);
                    Ok(())
                });
                if let Err(e) = r {
                    out.note(&format!("audio track {id}: AAC frame dropped: {e}"));
                    continue;
                }
            }
            Decoder::Opus(d, buf) => match d.decode(&f.data, 5760, buf) {
                Ok(n) => {
                    let planes: Vec<Vec<f32>> = (0..in_ch).map(|c| buf[..n * in_ch].iter().skip(c).step_by(in_ch).copied().collect()).collect();
                    let refs: Vec<&[f32]> = planes.iter().map(Vec::as_slice).collect();
                    push(&refs, n, &mut pcm);
                }
                Err(e) => {
                    out.note(&format!("audio track {id}: Opus frame dropped: {e}"));
                    continue;
                }
            },
            Decoder::L16 => {
                let samples = f.data.len() / 2 / in_ch;
                let planes: Vec<Vec<f32>> = (0..in_ch)
                    .map(|c| (0..samples).map(|i| l16_sample(&f.data, i * in_ch + c)).collect())
                    .collect();
                let refs: Vec<&[f32]> = planes.iter().map(Vec::as_slice).collect();
                push(&refs, samples, &mut pcm);
            }
            Decoder::Alaw | Decoder::Ulaw => {
                let alaw = matches!(dec, Decoder::Alaw);
                let mono: Vec<f32> =
                    f.data.iter().map(|&b| (if alaw { alaw_to_linear(b) } else { ulaw_to_linear(b) }) as f32 / 32768.0).collect();
                push(&[&mono], mono.len(), &mut pcm);
            }
        }
        let samples = (pcm.len() / out_ch) as u64;
        if samples == 0 {
            continue;
        }
        // Start (again) on the first frame and after a gap or a jump.
        let jumped = next_in.is_none_or(|n| f.pts.abs_diff(n) > in_rate as u64 / 5);
        if jumped {
            if next_in.is_some() {
                encode(&mut fifo, &mut out_pts, true, &mut enc);
                rs.reset();
            }
            fifo.clear();
            out_pts = ((f.pts as u128 * out_rate as u128 / in_rate as u128) as u64).saturating_sub(delay);
        }
        next_in = Some(f.pts + samples);
        rs.push(&pcm, &mut fifo);
        encode(&mut fifo, &mut out_pts, false, &mut enc);
    }
    rs.flush(&mut fifo);
    encode(&mut fifo, &mut out_pts, true, &mut enc);
    if let Encoder::Aac(e) = &mut enc {
        let mut tail = Vec::new();
        let _ = e.finish(|f| {
            tail.push((f.samples, f.payload.to_vec()));
            Ok(())
        });
        for (samples, p) in tail {
            out.packet(id, false, out_pts, &p);
            out_pts += samples as u64;
        }
    }
}

/// Planar decoder output -> interleaved with `ch` channels (mono mix or duplicate).
fn mix(planes: &[&[f32]], samples: usize, ch: usize, out: &mut Vec<f32>) {
    let n = planes.len().max(1);
    for i in 0..samples {
        if ch == 1 || planes.len() == 1 {
            let v = planes.iter().map(|p| p.get(i).copied().unwrap_or(0.0)).sum::<f32>() / n as f32;
            out.extend(std::iter::repeat_n(v, ch));
        } else {
            for c in 0..ch {
                out.push(planes[c.min(planes.len() - 1)].get(i).copied().unwrap_or(0.0));
            }
        }
    }
}

/// Fixed-ratio resampling in 20 ms input chunks (none when the rates match). The resampler's start-up delay
/// is cut off, so the output stays aligned with the input.
struct Resample {
    fft: Option<Fft<f32>>,
    ch: usize,
    pending: Vec<f32>,
    out: Vec<f32>,
    skip: usize,
}

impl Resample {
    fn new(from: u32, to: u32, ch: usize) -> Result<Self, String> {
        let fft = if from == to {
            None
        } else {
            Some(Fft::<f32>::new(from as usize, to as usize, (from / 50) as usize, ch, FixedSync::Input).map_err(|e| format!("resampler {from} -> {to} Hz: {e}"))?)
        };
        let mut r = Self { fft, ch, pending: Vec::new(), out: Vec::new(), skip: 0 };
        r.reset();
        Ok(r)
    }

    fn reset(&mut self) {
        self.pending.clear();
        if let Some(f) = &mut self.fft {
            f.reset();
            self.skip = f.output_delay();
            self.out = vec![0.0; f.output_frames_max() * self.ch];
        }
    }

    fn push(&mut self, pcm: &[f32], fifo: &mut Vec<f32>) {
        let Some(fft) = &mut self.fft else {
            fifo.extend_from_slice(pcm);
            return;
        };
        self.pending.extend_from_slice(pcm);
        loop {
            let need = fft.input_frames_next();
            if self.pending.len() < need * self.ch {
                break;
            }
            let input = InterleavedSlice::new(&self.pending[..need * self.ch], self.ch, need).expect("input adapter");
            let cap = self.out.len() / self.ch;
            let mut output = InterleavedSlice::new_mut(&mut self.out, self.ch, cap).expect("output adapter");
            let (used, made) = fft.process_into_buffer(&input, &mut output, None).expect("resample");
            self.pending.drain(..used * self.ch);
            let drop = self.skip.min(made);
            self.skip -= drop;
            fifo.extend_from_slice(&self.out[drop * self.ch..made * self.ch]);
        }
    }

    /// Pushes out what is still buffered, padded with silence.
    fn flush(&mut self, fifo: &mut Vec<f32>) {
        if let Some(fft) = &self.fft {
            let need = fft.input_frames_next();
            let have = self.pending.len() / self.ch;
            if have > 0 {
                let pad = vec![0.0; (need - have % need) % need * self.ch + fft.output_delay() * self.ch];
                self.push(&pad, fifo);
            }
        }
    }
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

// G.711 (ITU-T), the classic Sun reference algorithms.

/// Sample `i` of big-endian 16-bit PCM, as -1.0..1.0.
fn l16_sample(data: &[u8], i: usize) -> f32 {
    i16::from_be_bytes([data[2 * i], data[2 * i + 1]]) as f32 / 32768.0
}

fn alaw_to_linear(a: u8) -> i16 {
    let a = a ^ 0x55;
    let mut t = ((a & 0x0f) as i16) << 4;
    let seg = (a & 0x70) >> 4;
    match seg {
        0 => t += 8,
        1 => t += 0x108,
        _ => {
            t += 0x108;
            t <<= seg - 1;
        }
    }
    if a & 0x80 != 0 { t } else { -t }
}

fn ulaw_to_linear(u: u8) -> i16 {
    let u = !u;
    let mut t = (((u & 0x0f) as i16) << 3) + 0x84;
    t <<= (u & 0x70) >> 4;
    if u & 0x80 != 0 { 0x84 - t } else { t - 0x84 }
}

const SEG_END: [i16; 8] = [0xFF, 0x1FF, 0x3FF, 0x7FF, 0xFFF, 0x1FFF, 0x3FFF, 0x7FFF];

fn linear_to_alaw(pcm: i16) -> u8 {
    let mut v = pcm >> 3;
    let mask = if v >= 0 {
        0xD5
    } else {
        v = -v - 1;
        0x55
    };
    let seg = SEG_END[..].iter().take(8).position(|&e| v <= e >> 3).unwrap_or(8);
    if seg >= 8 {
        return 0x7F ^ mask;
    }
    let mut a = (seg as u8) << 4;
    a |= if seg < 2 { ((v >> 1) & 0x0F) as u8 } else { ((v >> seg) & 0x0F) as u8 };
    a ^ mask
}

fn linear_to_ulaw(pcm: i16) -> u8 {
    const BIAS: i32 = 0x84;
    const CLIP: i32 = 8159;
    let mut v = (pcm as i32) >> 2;
    let mask = if v < 0 {
        v = -v;
        0x7F
    } else {
        0xFF
    };
    v = v.min(CLIP) + (BIAS >> 2);
    let seg = (0..8).position(|s| v <= (SEG_END[s] as i32) >> 2).unwrap_or(8);
    if seg >= 8 {
        return (0x7F ^ mask) as u8;
    }
    let u = ((seg as i32) << 4) | ((v >> (seg + 1)) & 0x0F);
    (u ^ mask) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn l16_is_big_endian() {
        let data = [0x40, 0x00, 0xC0, 0x00, 0x00, 0x01];
        assert_eq!(l16_sample(&data, 0), 0.5);
        assert_eq!(l16_sample(&data, 1), -0.5);
        assert_eq!(l16_sample(&data, 2), 1.0 / 32768.0);
    }

    #[test]
    fn g711_round_trips() {
        for v in [-32000i16, -1000, -10, 0, 10, 1000, 32000] {
            let a = alaw_to_linear(linear_to_alaw(v));
            let u = ulaw_to_linear(linear_to_ulaw(v));
            let tol = (v.unsigned_abs() as i32 / 16).max(16);
            assert!((a as i32 - v as i32).abs() <= tol, "alaw {v} -> {a}");
            assert!((u as i32 - v as i32).abs() <= tol, "ulaw {v} -> {u}");
        }
    }

    #[test]
    fn hex() {
        assert_eq!(unhex("1408"), Some(vec![0x14, 0x08]));
        assert_eq!(unhex("140"), None);
    }
}
