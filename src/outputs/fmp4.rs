//! Fragmented MP4 (CMAF) writing for HLS: an init segment (H.264 or H.265
//! video and optional AAC audio) and moof+mdat fragments. Only what HLS
//! players need.

pub const VIDEO_ID: u32 = 1;
pub const AUDIO_ID: u32 = 2;
pub const VIDEO_RATE: u32 = 90_000;

pub struct Video {
    /// H.265 only: the video parameter set and what its SPS says (`hvc1`);
    /// without them the track is H.264 (`avc1`).
    pub hevc: Option<(Vec<u8>, crate::h264::H265Sps)>,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

pub struct Audio {
    pub rate: u32,
    pub channels: u16,
    /// AudioSpecificConfig (the SDP's `config=`).
    pub config: Vec<u8>,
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

/// The init segment (ftyp + moov).
pub fn init(v: &Video, a: Option<&Audio>) -> Vec<u8> {
    let mut o = Vec::with_capacity(1024);
    bx(&mut o, b"ftyp", |o| {
        o.extend_from_slice(b"iso5");
        u32(o, 512);
        for b in [b"iso5", b"iso6", b"mp41"] {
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
            u32(o, 3);
        });
        trak(o, VIDEO_ID, VIDEO_RATE, Some((v.width, v.height)), |o| visual(o, v));
        if let Some(a) = a {
            trak(o, AUDIO_ID, a.rate, None, |o| mp4a(o, a));
        }
        bx(o, b"mvex", |o| {
            for id in [Some(VIDEO_ID), a.map(|_| AUDIO_ID)].into_iter().flatten() {
                full(o, b"trex", 0, 0, |o| {
                    u32(o, id);
                    u32(o, 1);
                    u32(o, 0);
                    u32(o, 0);
                    u32(o, 0);
                });
            }
        });
    });
    o
}

fn trak(o: &mut Vec<u8>, id: u32, rate: u32, size: Option<(u32, u32)>, entry: impl FnOnce(&mut Vec<u8>)) {
    let video = size.is_some();
    bx(o, b"trak", |o| {
        full(o, b"tkhd", 0, 3, |o| {
            u32(o, 0);
            u32(o, 0);
            u32(o, id);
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

/// The video sample entry: `avc1`, or `hvc1` for H.265 (the tag Apple's
/// players need; parameter sets then live here, not in the samples).
fn visual(o: &mut Vec<u8>, v: &Video) {
    bx(o, if v.hevc.is_some() { b"hvc1" } else { b"avc1" }, |o| {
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
        if let Some((vps, sps)) = &v.hevc {
            hvcc(o, vps, &v.sps, &v.pps, sps);
            return;
        }
        bx(o, b"avcC", |o| {
            let s = &v.sps;
            o.extend_from_slice(&[1, s.get(1).copied().unwrap_or(66), s.get(2).copied().unwrap_or(0), s.get(3).copied().unwrap_or(30)]);
            o.push(0xff); // 4-byte NAL lengths
            o.push(0xe1); // one SPS
            u16(o, s.len() as u16);
            o.extend_from_slice(s);
            o.push(1);
            u16(o, v.pps.len() as u16);
            o.extend_from_slice(&v.pps);
        });
    });
}

/// HEVCDecoderConfigurationRecord (ISO/IEC 14496-15, 8.3.3.1).
fn hvcc(o: &mut Vec<u8>, vps: &[u8], sps_nal: &[u8], pps: &[u8], sps: &crate::h264::H265Sps) {
    bx(o, b"hvcC", |o| {
        o.push(1);
        o.extend_from_slice(&sps.profile_tier_level);
        u16(o, 0xf000); // min_spatial_segmentation_idc 0
        o.push(0xfc); // parallelismType 0
        o.push(0xfc | (sps.chroma_format as u8 & 3));
        o.push(0xf8 | (sps.luma_bits.saturating_sub(8) as u8 & 7));
        o.push(0xf8 | (sps.chroma_bits.saturating_sub(8) as u8 & 7));
        u16(o, 0); // avgFrameRate unknown
        // constantFrameRate 0, numTemporalLayers, temporalIdNested, 4-byte NAL lengths
        o.push((((sps.sub_layers as u8 + 1) & 7) << 3) | (u8::from(sps.temporal_id_nesting) << 2) | 3);
        o.push(3);
        for (kind, nal) in [(32u8, vps), (33, sps_nal), (34, pps)] {
            o.push(0x80 | kind); // array_completeness: all of this type are here
            u16(o, 1);
            u16(o, nal.len() as u16);
            o.extend_from_slice(nal);
        }
    });
}

fn mp4a(o: &mut Vec<u8>, a: &Audio) {
    bx(o, b"mp4a", |o| {
        o.extend_from_slice(&[0; 6]);
        u16(o, 1);
        o.extend_from_slice(&[0; 8]);
        u16(o, a.channels);
        u16(o, 16);
        u16(o, 0);
        u16(o, 0);
        u32(o, a.rate << 16);
        full(o, b"esds", 0, 0, |o| {
            let dsi_len = a.config.len() as u8;
            let dcd_len = 13 + 2 + dsi_len;
            let es_len = 3 + 2 + dcd_len + 3;
            o.extend_from_slice(&[0x03, es_len, 0, 0, 0]);
            o.extend_from_slice(&[0x04, dcd_len, 0x40, 0x15, 0, 0, 0]);
            u32(o, 0);
            u32(o, 0);
            o.extend_from_slice(&[0x05, dsi_len]);
            o.extend_from_slice(&a.config);
            o.extend_from_slice(&[0x06, 1, 2]);
        });
    });
}

/// A producer reference time box (`prft`, version 1): the wall-clock time (64-bit NTP) at which the
/// fragment that follows begins, and its first decode time on `track`'s clock. HomeKit Secure Video 3 needs
/// one in front of every fragment; flags 0 (tvOS 27 hubs take that; FFmpeg's 24 has been seen to crash them).
pub fn prft(track: u32, ntp: u64, media_time: u64) -> Vec<u8> {
    let mut o = Vec::with_capacity(32);
    full(&mut o, b"prft", 1, 0, |o| {
        u32(o, track);
        u64(o, ntp);
        u64(o, media_time);
    });
    o
}

/// A fragment: moof + mdat for the given runs (video first, then audio).
pub fn fragment(seq: u32, runs: &[(u32, &Run)]) -> Vec<u8> {
    let runs: Vec<_> = runs.iter().filter(|(_, r)| !r.is_empty()).collect();
    let mut o = Vec::with_capacity(runs.iter().map(|(_, r)| r.data.len() + 16 * r.samples.len()).sum::<usize>() + 256);
    let mut offsets = Vec::new();
    bx(&mut o, b"moof", |o| {
        full(o, b"mfhd", 0, 0, |o| u32(o, seq));
        for (id, r) in &runs {
            bx(o, b"traf", |o| {
                full(o, b"tfhd", 0, 0x02_0000, |o| u32(o, *id));
                full(o, b"tfdt", 1, 0, |o| u64(o, r.base));
                full(o, b"trun", 0, 0x0701, |o| {
                    u32(o, r.samples.len() as u32);
                    offsets.push(o.len());
                    u32(o, 0);
                    for s in &r.samples {
                        u32(o, s.duration);
                        u32(o, s.size);
                        u32(o, if s.key || *id == AUDIO_ID { 0x0200_0000 } else { 0x0101_0000 });
                    }
                });
            });
        }
    });
    let moof_len = o.len();
    let mut at = moof_len + 8;
    for (pos, (_, r)) in offsets.iter().zip(&runs) {
        o[*pos..*pos + 4].copy_from_slice(&(at as u32).to_be_bytes());
        at += r.data.len();
    }
    bx(&mut o, b"mdat", |o| {
        for (_, r) in &runs {
            o.extend_from_slice(&r.data);
        }
    });
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Walks top-level boxes: (type, size).
    fn boxes(b: &[u8]) -> Vec<(String, usize)> {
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
    fn h265_init_is_hvc1() {
        let sps = crate::h264::H265Sps {
            profile_tier_level: [1, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 120],
            chroma_format: 1,
            luma_bits: 8,
            chroma_bits: 8,
            sub_layers: 0,
            temporal_id_nesting: true,
            width: 1280,
            height: 720,
        };
        let v = Video { hevc: Some((vec![0x40, 1, 0xc], sps)), sps: vec![0x42, 1, 1], pps: vec![0x44, 1], width: 1280, height: 720 };
        let b = init(&v, None);
        boxes(&b);
        let at = b.windows(4).position(|w| w == b"hvcC").expect("hvcC");
        let rec = &b[at + 4..];
        assert_eq!(rec[0], 1);
        assert_eq!(&rec[1..13], &v.hevc.as_ref().unwrap().1.profile_tier_level);
        assert_eq!(rec[16], 0xfd, "4:2:0");
        assert_eq!(rec[21] & 7, 0b111, "1 layer, nested, 4-byte lengths");
        assert_eq!(rec[22], 3, "VPS, SPS and PPS arrays");
        assert_eq!(rec[23], 0x80 | 32);
        assert!(b.windows(4).any(|w| w == b"hvc1") && !b.windows(4).any(|w| w == b"avc1"));
    }

    #[test]
    fn prft_layout() {
        let b = prft(1, 0x0102_0304_0506_0708, 90_000);
        assert_eq!(b.len(), 32);
        assert_eq!(&b[..12], &[0, 0, 0, 32, b'p', b'r', b'f', b't', 1, 0, 0, 0]);
        assert_eq!(&b[12..16], &[0, 0, 0, 1]);
        assert_eq!(&b[16..24], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(u64::from_be_bytes(b[24..32].try_into().unwrap()), 90_000);
    }

    #[test]
    fn init_has_both_tracks() {
        let v = Video { hevc: None, sps: vec![0x67, 0x64, 0, 0x28, 1], pps: vec![0x68, 1], width: 1920, height: 1080 };
        let a = Audio { rate: 16000, channels: 1, config: vec![0x14, 0x08] };
        let b = init(&v, Some(&a));
        let top: Vec<_> = boxes(&b).into_iter().map(|(t, _)| t).collect();
        assert_eq!(top, ["ftyp", "moov"]);
        let s = String::from_utf8_lossy(&b);
        for k in ["avc1", "avcC", "mp4a", "esds", "trex", "soun", "vide"] {
            assert!(s.contains(k), "{k}");
        }
        assert!(!String::from_utf8_lossy(&init(&v, None)).contains("mp4a"));
    }

    #[test]
    fn fragment_offsets_point_at_the_data() {
        let mut v = Run::default();
        v.push(9000, b"VVVV", 3000, true);
        v.push(12000, b"vv", 3000, false);
        let mut a = Run::default();
        a.push(100, b"AAA", 1024, false);
        let f = fragment(7, &[(VIDEO_ID, &v), (AUDIO_ID, &a), (AUDIO_ID, &Run::default())]);
        let top = boxes(&f);
        assert_eq!(top.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(), ["moof", "mdat"]);
        assert_eq!(&f[f.len() - 9..], b"VVVVvvAAA");
        // Each trun's data offset (from the moof start) finds its run's bytes.
        let mut found = Vec::new();
        for i in 0..f.len() - 4 {
            if &f[i..i + 4] == b"trun" {
                let off = u32::from_be_bytes(f[i + 12..i + 16].try_into().unwrap()) as usize;
                found.push(f[off]);
            }
        }
        assert_eq!(found, [b'V', b'A']);
    }
}
