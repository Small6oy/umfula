//! ISO BMFF boxes for CMAF: one init segment per track (ftyp + moov) and
//! media fragments (moof + mdat). Based on umfula's HLS writer
//! (src/outputs/fmp4.rs), with an Opus sample entry and one track per file as
//! DASH representations have it.

/// Each DASH representation is its own file with one track.
pub const TRACK_ID: u32 = 1;

pub struct VideoCfg {
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

pub struct OpusCfg {
    pub channels: u8,
    /// The rate the audio was captured at (dOps InputSampleRate).
    pub input_rate: u32,
    pub pre_skip: u16,
}

pub enum Entry<'a> {
    Video(&'a VideoCfg),
    Opus(&'a OpusCfg),
}

/// One sample of a fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub duration: u32,
    pub size: u32,
    pub key: bool,
}

/// One track's samples in a fragment, with their data back to back.
#[derive(Default)]
pub struct Run {
    pub base: u64,
    pub samples: Vec<Sample>,
    pub data: Vec<u8>,
}

impl Run {
    pub fn push(&mut self, at: u64, data: &[u8], duration: u32, key: bool) {
        if self.samples.is_empty() {
            self.base = at;
        }
        self.samples.push(Sample { duration, size: data.len() as u32, key });
        self.data.extend_from_slice(data);
    }

    pub fn duration(&self) -> u64 {
        self.samples.iter().map(|s| s.duration as u64).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
}

fn u16(o: &mut Vec<u8>, v: u16) {
    o.extend_from_slice(&v.to_be_bytes());
}
fn u32(o: &mut Vec<u8>, v: u32) {
    o.extend_from_slice(&v.to_be_bytes());
}
fn u64(o: &mut Vec<u8>, v: u64) {
    o.extend_from_slice(&v.to_be_bytes());
}

fn bx(o: &mut Vec<u8>, kind: &[u8; 4], body: impl FnOnce(&mut Vec<u8>)) {
    let start = o.len();
    o.extend_from_slice(&[0; 4]);
    o.extend_from_slice(kind);
    body(o);
    let size = (o.len() - start) as u32;
    o[start..start + 4].copy_from_slice(&size.to_be_bytes());
}

fn full(o: &mut Vec<u8>, kind: &[u8; 4], version: u8, flags: u32, body: impl FnOnce(&mut Vec<u8>)) {
    bx(o, kind, |o| {
        o.push(version);
        o.extend_from_slice(&flags.to_be_bytes()[1..]);
        body(o);
    });
}

const MATRIX: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];

/// The init segment of one track (ftyp + moov), `timescale` its media time scale.
pub fn init(entry: Entry, timescale: u32) -> Vec<u8> {
    let mut o = Vec::with_capacity(1024);
    bx(&mut o, b"ftyp", |o| {
        o.extend_from_slice(b"iso5");
        u32(o, 512);
        for b in [b"iso5", b"iso6", b"mp41", b"cmfc"] {
            o.extend_from_slice(b);
        }
    });
    bx(&mut o, b"moov", |o| {
        full(o, b"mvhd", 0, 0, |o| {
            u32(o, 0);
            u32(o, 0);
            u32(o, 1000);
            u32(o, 0);
            u32(o, 0x0001_0000);
            u16(o, 0x0100);
            o.extend_from_slice(&[0; 10]);
            MATRIX.iter().for_each(|m| u32(o, *m));
            o.extend_from_slice(&[0; 24]);
            u32(o, TRACK_ID + 1);
        });
        let size = match &entry {
            Entry::Video(v) => Some((v.width, v.height)),
            Entry::Opus(_) => None,
        };
        trak(o, timescale, size, |o| match entry {
            Entry::Video(v) => avc1(o, v),
            Entry::Opus(a) => opus(o, a),
        });
        bx(o, b"mvex", |o| {
            full(o, b"trex", 0, 0, |o| {
                u32(o, TRACK_ID);
                u32(o, 1);
                u32(o, 0);
                u32(o, 0);
                u32(o, 0);
            });
        });
    });
    o
}

fn trak(o: &mut Vec<u8>, rate: u32, size: Option<(u32, u32)>, entry: impl FnOnce(&mut Vec<u8>)) {
    let video = size.is_some();
    bx(o, b"trak", |o| {
        full(o, b"tkhd", 0, 3, |o| {
            u32(o, 0);
            u32(o, 0);
            u32(o, TRACK_ID);
            u32(o, 0);
            u32(o, 0);
            o.extend_from_slice(&[0; 8]);
            u16(o, 0);
            u16(o, 0);
            u16(o, if video { 0 } else { 0x0100 });
            u16(o, 0);
            MATRIX.iter().for_each(|m| u32(o, *m));
            let (w, h) = size.unwrap_or((0, 0));
            u32(o, w << 16);
            u32(o, h << 16);
        });
        bx(o, b"mdia", |o| {
            full(o, b"mdhd", 0, 0, |o| {
                u32(o, 0);
                u32(o, 0);
                u32(o, rate);
                u32(o, 0);
                u16(o, 0x55c4); // "und"
                u16(o, 0);
            });
            full(o, b"hdlr", 0, 0, |o| {
                u32(o, 0);
                o.extend_from_slice(if video { b"vide" } else { b"soun" });
                o.extend_from_slice(&[0; 12]);
                o.extend_from_slice(if video { b"VideoHandler\0" } else { b"SoundHandler\0" });
            });
            bx(o, b"minf", |o| {
                if video {
                    full(o, b"vmhd", 0, 1, |o| o.extend_from_slice(&[0; 8]));
                } else {
                    full(o, b"smhd", 0, 0, |o| o.extend_from_slice(&[0; 4]));
                }
                bx(o, b"dinf", |o| {
                    full(o, b"dref", 0, 0, |o| {
                        u32(o, 1);
                        full(o, b"url ", 0, 1, |_| {});
                    });
                });
                bx(o, b"stbl", |o| {
                    full(o, b"stsd", 0, 0, |o| {
                        u32(o, 1);
                        entry(o);
                    });
                    full(o, b"stts", 0, 0, |o| u32(o, 0));
                    full(o, b"stsc", 0, 0, |o| u32(o, 0));
                    full(o, b"stsz", 0, 0, |o| {
                        u32(o, 0);
                        u32(o, 0);
                    });
                    full(o, b"stco", 0, 0, |o| u32(o, 0));
                });
            });
        });
    });
}

fn avc1(o: &mut Vec<u8>, v: &VideoCfg) {
    bx(o, b"avc1", |o| {
        o.extend_from_slice(&[0; 6]);
        u16(o, 1);
        o.extend_from_slice(&[0; 16]);
        u16(o, v.width as u16);
        u16(o, v.height as u16);
        u32(o, 0x0048_0000);
        u32(o, 0x0048_0000);
        u32(o, 0);
        u16(o, 1);
        o.extend_from_slice(&[0; 32]);
        u16(o, 0x0018);
        u16(o, 0xffff);
        bx(o, b"avcC", |o| {
            let s = &v.sps;
            let profile = s.get(1).copied().unwrap_or(66);
            o.extend_from_slice(&[1, profile, s.get(2).copied().unwrap_or(0), s.get(3).copied().unwrap_or(30)]);
            o.push(0xff); // 4-byte NAL lengths
            o.push(0xe1); // one SPS
            u16(o, s.len() as u16);
            o.extend_from_slice(s);
            o.push(1);
            u16(o, v.pps.len() as u16);
            o.extend_from_slice(&v.pps);
            if matches!(profile, 100 | 110 | 122 | 144) {
                // High profiles: chroma format 4:2:0, 8-bit, no SPS extensions (ISO/IEC 14496-15 5.3.3.1).
                o.extend_from_slice(&[0xfc | 1, 0xf8, 0xf8, 0]);
            }
        });
    });
}

/// Opus in ISO BMFF ("Encapsulation of Opus in ISO Base Media File Format"):
/// sample entry "Opus" with a "dOps" box; the media time scale is 48 kHz.
fn opus(o: &mut Vec<u8>, a: &OpusCfg) {
    bx(o, b"Opus", |o| {
        o.extend_from_slice(&[0; 6]);
        u16(o, 1);
        o.extend_from_slice(&[0; 8]);
        u16(o, a.channels as u16);
        u16(o, 16);
        u16(o, 0);
        u16(o, 0);
        u32(o, 48_000 << 16);
        bx(o, b"dOps", |o| {
            o.push(0); // version
            o.push(a.channels);
            u16(o, a.pre_skip);
            u32(o, a.input_rate);
            u16(o, 0); // output gain
            o.push(0); // channel mapping family 0: mono or stereo
        });
    });
}

/// The segment type box at the start of each media segment.
pub fn styp() -> Vec<u8> {
    let mut o = Vec::with_capacity(24);
    bx(&mut o, b"styp", |o| {
        o.extend_from_slice(b"msdh");
        u32(o, 0);
        for b in [b"msdh", b"msix"] {
            o.extend_from_slice(b);
        }
    });
    o
}

/// A fragment: moof + mdat for one track's run.
pub fn fragment(seq: u32, r: &Run, video: bool) -> Vec<u8> {
    let mut o = Vec::with_capacity(r.data.len() + 16 * r.samples.len() + 128);
    let mut offset_at = 0;
    bx(&mut o, b"moof", |o| {
        full(o, b"mfhd", 0, 0, |o| u32(o, seq));
        bx(o, b"traf", |o| {
            full(o, b"tfhd", 0, 0x02_0000, |o| u32(o, TRACK_ID));
            full(o, b"tfdt", 1, 0, |o| u64(o, r.base));
            full(o, b"trun", 0, 0x0701, |o| {
                u32(o, r.samples.len() as u32);
                offset_at = o.len();
                u32(o, 0);
                for s in &r.samples {
                    u32(o, s.duration);
                    u32(o, s.size);
                    u32(o, if s.key || !video { 0x0200_0000 } else { 0x0101_0000 });
                }
            });
        });
    });
    let data_offset = (o.len() + 8) as u32;
    o[offset_at..offset_at + 4].copy_from_slice(&data_offset.to_be_bytes());
    bx(&mut o, b"mdat", |o| o.extend_from_slice(&r.data));
    o
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Walks top-level boxes: (type, size).
    pub fn boxes(b: &[u8]) -> Vec<(String, usize)> {
        let mut out = Vec::new();
        let mut i = 0;
        while i + 8 <= b.len() {
            let size = u32::from_be_bytes(b[i..i + 4].try_into().unwrap()) as usize;
            out.push((String::from_utf8_lossy(&b[i + 4..i + 8]).into_owned(), size));
            assert!(size >= 8 && i + size <= b.len(), "box sizes add up");
            i += size;
        }
        assert_eq!(i, b.len());
        out
    }

    #[test]
    fn video_init_has_high_profile_avcc() {
        let v = VideoCfg { sps: vec![0x67, 0x64, 0, 0x33, 1], pps: vec![0x68, 1], width: 2560, height: 1440 };
        let b = init(Entry::Video(&v), 90_000);
        assert_eq!(boxes(&b).into_iter().map(|(t, _)| t).collect::<Vec<_>>(), ["ftyp", "moov"]);
        let i = b.windows(4).position(|w| w == b"avcC").unwrap();
        let avcc_len = u32::from_be_bytes(b[i - 4..i].try_into().unwrap()) as usize;
        // header 8 + 5 + 1 + 2+5 + 1 + 2+2 + 4 (High extension)
        assert_eq!(avcc_len, 8 + 5 + 1 + 7 + 1 + 4 + 4);
        assert!(String::from_utf8_lossy(&b).contains("vide"));
    }

    #[test]
    fn opus_init_has_dops() {
        let a = OpusCfg { channels: 1, input_rate: 16_000, pre_skip: 312 };
        let b = init(Entry::Opus(&a), 48_000);
        let i = b.windows(4).position(|w| w == b"dOps").unwrap();
        assert_eq!(&b[i + 4..i + 15], &[0, 1, 0x01, 0x38, 0, 0, 0x3e, 0x80, 0, 0, 0]);
        assert!(String::from_utf8_lossy(&b).contains("soun"));
    }

    #[test]
    fn fragment_offset_points_at_the_data() {
        let mut r = Run::default();
        r.push(9000, b"VVVV", 4500, true);
        r.push(13500, b"vv", 4500, false);
        let f = fragment(3, &r, true);
        assert_eq!(boxes(&f).into_iter().map(|(t, _)| t).collect::<Vec<_>>(), ["moof", "mdat"]);
        let i = f.windows(4).position(|w| w == b"trun").unwrap();
        let off = u32::from_be_bytes(f[i + 12..i + 16].try_into().unwrap()) as usize;
        assert_eq!(&f[off..off + 6], b"VVVVvv");
    }
}
