//! Writes a clip from captured frames (umfula-snap input: 4-byte BE length +
//! Annex-B access unit), for checking the output with other tools.
//!
//!     feed <frames.bin> <out dir> <width> <height> <fps> <segment ms> [chunk ms] [repeat]
//!
//! Optional Opus audio: set OPUS=<packets.bin> (same framing, 20 ms packets,
//! timestamps at 48 kHz).

use umfula_cmaf::dash::{Config, Writer};

fn frames(path: &str) -> Vec<Vec<u8>> {
    let b = std::fs::read(path).expect("input");
    let (mut i, mut out) = (0, Vec::new());
    while i + 4 <= b.len() {
        let n = u32::from_be_bytes(b[i..i + 4].try_into().unwrap()) as usize;
        out.push(b[i + 4..i + 4 + n].to_vec());
        i += 4 + n;
    }
    out
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let num = |i: usize, d: u32| a.get(i).and_then(|s| s.parse().ok()).unwrap_or(d);
    let video = frames(&a[1]);
    let (w, h, fps, seg, chunk, repeat) = (num(3, 640), num(4, 360), num(5, 20), num(6, 4000), num(7, 0), num(8, 1));
    let opus = std::env::var("OPUS").ok().map(|p| frames(&p)).unwrap_or_default();
    let cfg = Config {
        has_video: true,
        has_audio: !opus.is_empty(),
        width: w,
        height: h,
        frame_rate: fps,
        video_bitrate: 2_000_000,
        audio_rate: 48_000,
        audio_channels: 2,
        audio_bitrate: 32_000,
        segment_ms: seg,
        chunk_ms: chunk,
    };
    let mut wr = Writer::new(std::path::Path::new(&a[2]), cfg).expect("writer");
    let total = video.len() * repeat as usize;
    let mut audio_i = 0usize;
    for n in 0..total {
        let au = &video[n % video.len()];
        let key = au.windows(4).any(|x| x[..3] == [0, 0, 1] && x[3] & 0x1f == 5);
        let pts = n as i64 * 90_000 / fps as i64;
        wr.write(true, au, pts, key).expect("write video");
        // Interleave audio up to this frame's time, as the recorder does.
        while !opus.is_empty() && (audio_i as i64 * 20) <= pts / 90 {
            let p = &opus[audio_i % opus.len()];
            wr.write(false, p, audio_i as i64 * 960, true).expect("write audio");
            audio_i += 1;
        }
    }
    wr.finish().expect("finish");
    eprintln!("{total} frames, {audio_i} audio packets");
}
