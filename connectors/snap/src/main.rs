//! umfula-snap: frames of a stream in, one JPEG of the newest picture out.
//!
//!     umfula-snap h264|h265 [width] [quality 1-100]
//!
//! stdin carries access units, each as a 4-byte big-endian length and the
//! frame in Annex-B, starting with a key frame. umfula runs this once per
//! snapshot request, so nothing stays running and a decoder crash cannot take
//! umfula down.
//!
//! All Rust, no C: decoding with rusty_h264-decoder (H.264) and rusty_h265
//! (H.265), both pure Rust and pixel-exact with FFmpeg on our cameras'
//! streams. Range expansion, scaling and the JPEG encoding are ours: the
//! decoded 4:2:0 planes are scaled with an area average and encoded as YCbCr
//! directly, with no RGB step. width 0 (or wider than the picture) keeps the
//! camera's size.

use std::io::{Read, Write};

/// More input than this is not read (the newest picture is close to the end anyway).
const MAX_INPUT: usize = 48 << 20;

#[derive(Clone, Copy, PartialEq)]
enum Codec {
    H264,
    H265,
}

fn main() {
    if let Err(e) = run() {
        eprintln!("umfula-snap: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let codec = match args.first().map(String::as_str) {
        Some("h264") => Codec::H264,
        Some("h265") => Codec::H265,
        _ => return Err("usage: umfula-snap h264|h265 [width] [quality 1-100]".into()),
    };
    let want_width: u32 = args.get(1).and_then(|w| w.parse().ok()).unwrap_or(0);
    let quality: u8 = args.get(2).and_then(|q| q.parse().ok()).unwrap_or(80).clamp(1, 100);

    let mut input = Vec::new();
    std::io::stdin().take(MAX_INPUT as u64).read_to_end(&mut input).map_err(|e| format!("reading input: {e}"))?;
    let frames = split(&input);
    if frames.is_empty() {
        return Err("no input".into());
    }

    let planes = match codec {
        Codec::H264 => decode_h264(&frames)?,
        Codec::H265 => decode_h265(&frames)?,
    };
    let (w, h) = (planes.width, planes.height);
    let ow = if want_width > 0 && want_width < w { want_width } else { w } & !1;
    let oh = ((h as u64 * ow as u64 / w as u64) as u32) & !1;
    if ow < 16 || oh < 16 {
        return Err("picture too small".into());
    }
    let ycbcr = planes.to_ycbcr(ow, oh);
    let mut jpeg = Vec::with_capacity((ow * oh / 4) as usize);
    let mut enc = jpeg_encoder::Encoder::new(&mut jpeg, quality);
    enc.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
    enc.encode(&ycbcr, ow as u16, oh as u16, jpeg_encoder::ColorType::Ycbcr)
        .map_err(|e| format!("JPEG encoding failed: {e}"))?;
    std::io::stdout().write_all(&jpeg).and_then(|_| std::io::stdout().flush()).map_err(|e| format!("cannot write the JPEG: {e}"))?;
    eprintln!("umfula-snap: {} frames, {w}x{h} -> {ow}x{oh}, {} bytes", frames.len(), jpeg.len());
    Ok(())
}

/// Splits the length-prefixed input into frames; a cut-off last frame is dropped.
fn split(mut b: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    while b.len() >= 4 {
        let n = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize;
        if n == 0 || b.len() - 4 < n {
            break;
        }
        out.push(&b[4..4 + n]);
        b = &b[4 + n..];
    }
    out
}

/// The NAL units of an Annex-B access unit, without start codes.
fn nal_units(au: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (k, &s) in starts.iter().enumerate() {
        let mut end = starts.get(k + 1).map_or(au.len(), |&n| n - 3);
        while end > s && au[end - 1] == 0 {
            end -= 1; // the zero before a 4-byte start code, or trailing zeros
        }
        if end > s {
            out.push(&au[s..end]);
        }
    }
    out
}

/// Decodes every frame and keeps the last picture. A frame the decoder
/// refuses (damaged) is skipped; the next one may still decode.
fn decode_h264(frames: &[&[u8]]) -> Result<Planes, String> {
    let mut dec = rusty_h264_decoder::Decoder::new();
    let mut last = None;
    for f in frames {
        if let Ok(Some(pic)) = dec.decode(f) {
            last = Some(pic);
        }
    }
    let pic = last.ok_or("no picture decoded")?;
    let full = frames.iter().flat_map(|f| nal_units(f)).find_map(h264_full_range);
    let (w, h) = (pic.width, pic.height);
    Ok(Planes {
        width: w as u32,
        height: h as u32,
        planes: [(pic.y, w), (pic.u, w.div_ceil(2)), (pic.v, w.div_ceil(2))],
        limited: !full.unwrap_or(false),
    })
}

fn decode_h265(frames: &[&[u8]]) -> Result<Planes, String> {
    let mut dec = rusty_h265::Decoder::new();
    for f in frames {
        let _ = dec.push_annexb(f, None);
    }
    dec.flush();
    let mut last = None;
    while let Ok(frame) = dec.next_frame() {
        last = Some(frame);
    }
    let frame = last.ok_or("no picture decoded")?;
    let pic = &frame.picture;
    if pic.chroma_format_idc != 1 {
        return Err("only 4:2:0 pictures are supported".into());
    }
    let (cx, cy, cw, ch) = pic.crop;
    // Samples are u16 at any bit depth; 10- and 12-bit are narrowed to 8.
    let plane = |i: usize, x0: usize, y0: usize, w: usize, h: usize, depth: u8| {
        let p = &pic.planes[i];
        let shift = depth.saturating_sub(8);
        let mut out = Vec::with_capacity(w * h);
        for row in y0..y0 + h {
            out.extend(p.data[row * p.stride + x0..row * p.stride + x0 + w].iter().map(|&v| (v >> shift).min(255) as u8));
        }
        (out, w)
    };
    let full = frames.iter().flat_map(|f| nal_units(f)).find_map(h265_full_range);
    Ok(Planes {
        width: cw as u32,
        height: ch as u32,
        planes: [
            plane(0, cx, cy, cw, ch, pic.bit_depth_luma),
            plane(1, cx / 2, cy / 2, cw.div_ceil(2), ch.div_ceil(2), pic.bit_depth_chroma),
            plane(2, cx / 2, cy / 2, cw.div_ceil(2), ch.div_ceil(2), pic.bit_depth_chroma),
        ],
        limited: !full.unwrap_or(false),
    })
}

/// `video_full_range_flag` of an H.265 SPS NAL unit (type 33); false when the
/// SPS has no VUI or no video signal type (the default is studio range).
fn h265_full_range(nal: &[u8]) -> Option<bool> {
    if nal.len() < 3 || (nal[0] >> 1) & 0x3f != 33 {
        return None;
    }
    let rbsp = rusty_h265::nal::unescape(&nal[2..]);
    let sps = rusty_h265::ps::parse_sps(&rbsp.data).ok()?;
    Some(sps.vui.is_some_and(|v| v.video_full_range_flag))
}

/// `video_full_range_flag` of an H.264 SPS NAL unit (type 7); false when the
/// SPS has no VUI or no video signal type. rusty_h264-decoder does not read
/// the VUI, so the SPS is walked here up to it (spec 7.3.2.1.1, E.1.1).
fn h264_full_range(nal: &[u8]) -> Option<bool> {
    if nal.first()? & 0x1f != 7 {
        return None;
    }
    let mut r = Bits::unescaped(&nal[1..]);
    let profile = r.bits(8)?;
    r.bits(16)?; // constraint flags, level
    r.ue()?; // sps id
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        let chroma = r.ue()?;
        if chroma == 3 {
            r.bit()?; // separate_colour_plane_flag
        }
        r.ue()?; // bit_depth_luma_minus8
        r.ue()?; // bit_depth_chroma_minus8
        r.bit()?; // qpprime_y_zero_transform_bypass_flag
        if r.bit()? == 1 {
            for i in 0..if chroma == 3 { 12 } else { 8 } {
                if r.bit()? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i32, 8i32);
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + r.se()? + 256) % 256;
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num_minus4
    match r.ue()? {
        0 => {
            r.ue()?;
        }
        1 => {
            r.bit()?;
            r.se()?;
            r.se()?;
            for _ in 0..r.ue()? {
                r.se()?;
            }
        }
        _ => {}
    }
    r.ue()?; // max_num_ref_frames
    r.bit()?; // gaps_in_frame_num_value_allowed_flag
    r.ue()?; // pic_width_in_mbs_minus1
    r.ue()?; // pic_height_in_map_units_minus1
    if r.bit()? == 0 {
        r.bit()?; // mb_adaptive_frame_field_flag
    }
    r.bit()?; // direct_8x8_inference_flag
    if r.bit()? == 1 {
        for _ in 0..4 {
            r.ue()?; // frame cropping offsets
        }
    }
    if r.bit()? == 0 {
        return Some(false); // no VUI
    }
    if r.bit()? == 1 && r.bits(8)? == 255 {
        r.bits(32)?; // sar_width, sar_height
    }
    if r.bit()? == 1 {
        r.bit()?; // overscan_appropriate_flag
    }
    if r.bit()? == 0 {
        return Some(false); // no video signal type
    }
    r.bits(3)?; // video_format
    Some(r.bit()? == 1)
}

/// A bit reader over an RBSP (emulation prevention bytes removed).
struct Bits {
    data: Vec<u8>,
    pos: usize,
}

impl Bits {
    fn unescaped(ebsp: &[u8]) -> Self {
        let mut data = Vec::with_capacity(ebsp.len());
        let mut zeros = 0;
        for &b in ebsp {
            if zeros >= 2 && b == 3 {
                zeros = 0;
                continue;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            data.push(b);
        }
        Self { data, pos: 0 }
    }
    fn bit(&mut self) -> Option<u32> {
        let b = *self.data.get(self.pos / 8)?;
        self.pos += 1;
        Some(((b >> (7 - (self.pos - 1) % 8)) & 1) as u32)
    }
    fn bits(&mut self, n: u32) -> Option<u32> {
        (0..n).try_fold(0, |a, _| Some(a << 1 | self.bit()?))
    }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.bits(zeros)?)
    }
    fn se(&mut self) -> Option<i32> {
        let k = self.ue()?;
        Some(if k % 2 == 1 { k.div_ceil(2) as i32 } else { -((k / 2) as i32) })
    }
}

/// A decoded 4:2:0 picture, 8 bits per sample.
struct Planes {
    width: u32,
    height: u32,
    /// Y, Cb, Cr with their strides.
    planes: [(Vec<u8>, usize); 3],
    /// Studio range (16-235) that JPEG's full range must be stretched from.
    limited: bool,
}

impl Planes {
    /// Interleaved full-range YCbCr at `ow` x `oh`.
    fn to_ycbcr(&self, ow: u32, oh: u32) -> Vec<u8> {
        let (w, h) = (self.width as usize, self.height as usize);
        let (ow, oh) = (ow as usize, oh as usize);
        let y = scale(&self.planes[0].0, self.planes[0].1, w, h, ow, oh);
        let cb = scale(&self.planes[1].0, self.planes[1].1, w.div_ceil(2), h.div_ceil(2), ow, oh);
        let cr = scale(&self.planes[2].0, self.planes[2].1, w.div_ceil(2), h.div_ceil(2), ow, oh);
        let (ly, lc): ([u8; 256], [u8; 256]) = if self.limited {
            (std::array::from_fn(|v| luma(v as u8)), std::array::from_fn(|v| chroma(v as u8)))
        } else {
            (std::array::from_fn(|v| v as u8), std::array::from_fn(|v| v as u8))
        };
        let mut out = Vec::with_capacity(ow * oh * 3);
        for i in 0..ow * oh {
            out.extend_from_slice(&[ly[y[i] as usize], lc[cb[i] as usize], lc[cr[i] as usize]]);
        }
        out
    }
}

/// Studio-range luma (16-235) to full range.
fn luma(v: u8) -> u8 {
    ((v.saturating_sub(16) as u32 * 255 + 109) / 219).min(255) as u8
}

/// Studio-range chroma (16-240 around 128) to full range.
fn chroma(v: u8) -> u8 {
    (128.0 + (v as f32 - 128.0) * 255.0 / 224.0).round().clamp(0.0, 255.0) as u8
}

/// Scales one plane to `ow` x `oh` by averaging the source area under each
/// output pixel (sharp enough for a snapshot, no ringing). Upscaling, as for
/// chroma at full size, repeats the nearest sample.
fn scale(src: &[u8], stride: usize, w: usize, h: usize, ow: usize, oh: usize) -> Vec<u8> {
    let mut out = vec![0u8; ow * oh];
    let span = |o: usize, n: usize, on: usize| {
        let a = o * n / on;
        let b = ((o + 1) * n / on).max(a + 1).min(n);
        (a, b)
    };
    let cols: Vec<(usize, usize)> = (0..ow).map(|x| span(x, w, ow)).collect();
    for oy in 0..oh {
        let (y0, y1) = span(oy, h, oh);
        for (ox, &(x0, x1)) in cols.iter().enumerate() {
            let mut sum = 0u32;
            for row in y0..y1 {
                let line = &src[row * stride..row * stride + w];
                sum += line[x0..x1].iter().map(|&v| v as u32).sum::<u32>();
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            out[oy * ow + ox] = ((sum + n / 2) / n) as u8;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_reads_length_prefixed_frames() {
        let input = [0, 0, 0, 2, 7, 7, 0, 0, 0, 1, 9, 0, 0, 0, 5, 1];
        assert_eq!(split(&input), vec![&[7u8, 7][..], &[9u8][..]], "the cut-off last frame is dropped");
    }

    #[test]
    fn ranges_stretch_to_full() {
        assert_eq!((luma(16), luma(235), luma(0), luma(255)), (0, 255, 0, 255));
        // 16 and 240 land on 0.5 and 255.5: either neighbour is right.
        assert_eq!((chroma(128), chroma(240)), (128, 255));
        assert!(chroma(16) <= 1);
    }

    #[test]
    fn scale_averages_and_repeats() {
        // 4x2 plane with stride 6 (padding bytes must be ignored).
        let src = [0, 100, 200, 255, 9, 9, 0, 100, 200, 255, 9, 9];
        assert_eq!(scale(&src, 6, 4, 2, 2, 1), vec![50, 228]);
        assert_eq!(scale(&[10, 20], 2, 2, 1, 4, 2), vec![10, 10, 20, 20, 10, 10, 20, 20]);
    }

    #[test]
    fn h264_range_from_sps() {
        let hex = |s: &str| (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect::<Vec<u8>>();
        // Thingino (entrance-cam_sub, High): full range, as FFmpeg reports (pc).
        let thingino = hex("27640033ad00ce80a02ff966e02020de00000300020000030064604000f4240005b8dffff814");
        assert_eq!(h264_full_range(&thingino), Some(true));
        // garage-cam (Main): studio range (tv).
        let garage = hex("274d0032e7405017fcb35010101f00000300010000030028335004e2007537fff028");
        assert_eq!(h264_full_range(&garage), Some(false));
        assert_eq!(h264_full_range(&[0x68, 0xee]), None, "not an SPS");
    }

    #[test]
    fn nal_units_split_on_both_start_codes() {
        let au = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 0];
        assert_eq!(nal_units(&au), vec![&[0x67u8, 1, 2][..], &[0x68u8, 3][..], &[0x65u8, 4][..]]);
    }
}
