//! umfula-snap: frames of a stream in, one JPEG of the newest picture out.
//!
//!     umfula-snap h264|h265 [width] [quality 1-100]
//!
//! stdin carries access units, each as a 4-byte big-endian length and the
//! frame in Annex-B, starting with a key frame. umfula runs this once per
//! snapshot request, so nothing stays running and a decoder crash cannot take
//! umfula down.
//!
//! Only the decoding is C (FFmpeg's libavcodec, through ffmpeg-next). Range
//! expansion, scaling and the JPEG encoding are Rust: the decoded 4:2:0
//! planes are scaled with an area average and encoded as YCbCr directly, with
//! no RGB step. width 0 (or wider than the picture) keeps the camera's size.

use std::io::{Read, Write};

use ffmpeg_next as ffmpeg;
use ffmpeg::codec;
use ffmpeg::format::Pixel;
use ffmpeg::util::color::Range;
use ffmpeg::util::frame::video::Video;

/// More input than this is not read (the newest picture is close to the end anyway).
const MAX_INPUT: usize = 48 << 20;

fn main() {
    if let Err(e) = run() {
        eprintln!("umfula-snap: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let id = match args.first().map(String::as_str) {
        Some("h264") => codec::Id::H264,
        Some("h265") => codec::Id::HEVC,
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

    let picture = decode(id, &frames)?;
    let planes = Planes::from_frame(&picture)?;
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

/// Decodes every frame and keeps the last picture.
fn decode(id: codec::Id, frames: &[&[u8]]) -> Result<Video, String> {
    ffmpeg::init().map_err(|e| format!("FFmpeg: {e}"))?;
    ffmpeg::util::log::set_level(ffmpeg::util::log::Level::Error);
    let codec = ffmpeg::decoder::find(id).ok_or("no decoder for this codec")?;
    let mut ctx = codec::Context::new_with_codec(codec);
    ctx.set_threading(codec::threading::Config { kind: codec::threading::Type::Slice, count: 2 });
    let mut dec = ctx.decoder().video().map_err(|e| format!("cannot open the decoder: {e}"))?;
    let mut last: Option<Video> = None;
    let mut got = Video::empty();
    let mut drain = |dec: &mut ffmpeg::decoder::Video, last: &mut Option<Video>| {
        while dec.receive_frame(&mut got).is_ok() {
            *last = Some(std::mem::replace(&mut got, Video::empty()));
        }
    };
    for f in frames {
        let packet = ffmpeg::Packet::copy(f);
        // A frame the decoder refuses (damaged) is skipped; the next one may still decode.
        if dec.send_packet(&packet).is_ok() {
            drain(&mut dec, &mut last);
        }
    }
    let _ = dec.send_eof();
    drain(&mut dec, &mut last);
    last.ok_or_else(|| "no picture decoded".into())
}

/// A decoded 4:2:0 picture, copied out of the decoder.
struct Planes {
    width: u32,
    height: u32,
    /// Y, Cb, Cr with their strides.
    planes: [(Vec<u8>, usize); 3],
    /// Studio range (16-235) that JPEG's full range must be stretched from.
    limited: bool,
}

impl Planes {
    fn from_frame(f: &Video) -> Result<Self, String> {
        let limited = match f.format() {
            Pixel::YUVJ420P => false,
            Pixel::YUV420P => f.color_range() != Range::JPEG,
            other => return Err(format!("pictures in {other:?} are not supported (8-bit 4:2:0 only)")),
        };
        let plane = |i: usize| (f.data(i).to_vec(), f.stride(i));
        Ok(Self { width: f.width(), height: f.height(), planes: [plane(0), plane(1), plane(2)], limited })
    }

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
}
