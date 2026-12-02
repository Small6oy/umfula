//! DASH output of the push-AV clip recorder: the files FFmpeg's DASH muxer
//! wrote for it (`-f dash -use_template 1 -use_timeline 0 -movflags
//! +cmaf+dash+delay_moov+skip_sidx+skip_trailer`), so the recorder's upload
//! and MPD code works unchanged:
//!
//! - `#__<n>__#.init`, `#__<n>__#segment_<NNNN>.m4s` per representation `n`
//!   (video first, then audio), each written as `<name>.tmp` and renamed, so
//!   a file is complete once it exists without its `.tmp`;
//! - `index.mpd`, with the SegmentTemplate line the recorder rewrites:
//!   dynamic (live) after each segment, static once the clip ends, as
//!   FFmpeg wrote it (a push-AV server takes a static MPD only after the
//!   segments).
//!
//! Segments are cut at the first video key frame at least the segment
//! duration after the segment's start (audio is cut with it); audio-only
//! clips cut on time. With a chunk duration, a segment holds one moof+mdat
//! per chunk.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::mp4::{self, Entry, OpusCfg, Run, VideoCfg};

pub const VIDEO_TIMESCALE: u32 = 90_000;
pub const OPUS_TIMESCALE: u32 = 48_000;
/// libopus' encoder delay at 48 kHz.
const OPUS_PRE_SKIP: u16 = 312;

#[derive(Debug, Clone, Default)]
pub struct Config {
    pub has_video: bool,
    pub has_audio: bool,
    pub width: u32,
    pub height: u32,
    pub frame_rate: u32,
    pub video_bitrate: u32,
    /// Time base of the audio timestamps (1/rate) and the captured rate.
    pub audio_rate: u32,
    pub audio_channels: u32,
    pub audio_bitrate: u32,
    pub segment_ms: u32,
    /// 0: one fragment per segment.
    pub chunk_ms: u32,
}

struct Track {
    video: bool,
    /// Representation id: the file name number.
    id: usize,
    /// Time scale of the timestamps handed in, and of the track.
    in_scale: u32,
    scale: u32,
    vcfg: Option<VideoCfg>,
    init_written: bool,
    run: Run,
    /// Fragments of the segment being written.
    seg: Vec<u8>,
    next_number: u32,
    /// Video: the last sample, written once the next one gives its duration.
    held: Option<(u64, Vec<u8>, bool)>,
    last_duration: u32,
    /// End of the last written sample, in track time.
    end: u64,
    bytes: u64,
}

impl Track {
    fn new(video: bool, id: usize, cfg: &Config) -> Self {
        let (in_scale, scale) = if video { (VIDEO_TIMESCALE, VIDEO_TIMESCALE) } else { (cfg.audio_rate.max(1), OPUS_TIMESCALE) };
        let fps = cfg.frame_rate.max(1);
        Track {
            video,
            id,
            in_scale,
            scale,
            vcfg: None,
            init_written: false,
            run: Run::default(),
            seg: Vec::new(),
            next_number: 1,
            held: None,
            last_duration: if video { VIDEO_TIMESCALE / fps } else { 960 },
            end: 0,
            bytes: 0,
        }
    }

    fn to_track_time(&self, pts: i64) -> u64 {
        (pts.max(0) as u128 * self.scale as u128 / self.in_scale as u128) as u64
    }

    fn push(&mut self, at: u64, data: &[u8], duration: u32, key: bool, seq: &mut u32, chunk_ms: u32) {
        self.run.push(at, data, duration, key);
        self.end = at + duration as u64;
        self.bytes += data.len() as u64;
        if chunk_ms > 0 && self.run.duration() >= chunk_ms as u64 * self.scale as u64 / 1000 {
            self.flush_run(seq);
        }
    }

    fn flush_run(&mut self, seq: &mut u32) {
        if !self.run.is_empty() {
            *seq += 1;
            self.seg.extend(mp4::fragment(*seq, &self.run, self.video));
            self.run = Run::default();
        }
    }

    /// Writes the held video sample with the duration up to `next`.
    fn release_held(&mut self, next: Option<u64>, seq: &mut u32, chunk_ms: u32) {
        if let Some((at, data, key)) = self.held.take() {
            let duration = match next {
                Some(n) if n > at => (n - at).min(u32::MAX as u64) as u32,
                _ => self.last_duration,
            };
            self.last_duration = duration;
            self.push(at, &data, duration, key, seq, chunk_ms);
        }
    }
}

pub struct Writer {
    dir: PathBuf,
    cfg: Config,
    tracks: Vec<Track>,
    seq: u32,
    /// Start of the segment being written, in ms.
    seg_start_ms: Option<i64>,
    longest_segment_ms: i64,
    last_segment_ms: i64,
    /// When the first sample was written (the MPD's availabilityStartTime).
    available_at: Option<std::time::SystemTime>,
}

impl Writer {
    pub fn new(dir: &Path, cfg: Config) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let mut tracks = Vec::new();
        if cfg.has_video {
            tracks.push(Track::new(true, tracks.len(), &cfg));
        }
        if cfg.has_audio {
            tracks.push(Track::new(false, tracks.len(), &cfg));
        }
        Ok(Writer {
            dir: dir.to_path_buf(),
            cfg,
            tracks,
            seq: 0,
            seg_start_ms: None,
            longest_segment_ms: 0,
            last_segment_ms: 0,
            available_at: None,
        })
    }

    /// One video access unit (Annex-B) or Opus packet; `pts` in the stream's
    /// time base (1/90000 video, 1/audio_rate audio), from the clip's start.
    pub fn write(&mut self, video: bool, data: &[u8], pts: i64, key: bool) -> std::io::Result<()> {
        let Some(ti) = self.tracks.iter().position(|t| t.video == video) else {
            return Ok(());
        };
        let chunk_ms = self.cfg.chunk_ms;
        let at = self.tracks[ti].to_track_time(pts);
        let at_ms = (at * 1000 / self.tracks[ti].scale as u64) as i64;
        if video {
            if self.tracks[ti].vcfg.is_none() {
                if !key {
                    return Ok(()); // a clip starts at a key frame
                }
                let (sps, pps) = parameter_sets(data);
                let (Some(sps), Some(pps)) = (sps, pps) else {
                    return Ok(());
                };
                self.tracks[ti].vcfg =
                    Some(VideoCfg { sps: sps.to_vec(), pps: pps.to_vec(), width: self.cfg.width, height: self.cfg.height });
            }
            let start = *self.seg_start_ms.get_or_insert(at_ms);
            self.available_at.get_or_insert_with(std::time::SystemTime::now);
            if key && at_ms - start >= self.cfg.segment_ms as i64 && self.tracks[ti].held.is_some() {
                self.tracks[ti].release_held(Some(at), &mut self.seq, chunk_ms);
                self.cut(at_ms)?;
            } else {
                self.tracks[ti].release_held(Some(at), &mut self.seq, chunk_ms);
            }
            self.tracks[ti].held = Some((at, avcc(data), key));
        } else {
            if self.cfg.has_video && self.seg_start_ms.is_none() {
                return Ok(()); // audio waits for the first video key frame
            }
            let start = *self.seg_start_ms.get_or_insert(at_ms);
            self.available_at.get_or_insert_with(std::time::SystemTime::now);
            if !self.cfg.has_video && at_ms - start >= self.cfg.segment_ms as i64 {
                self.cut(at_ms)?;
            }
            let duration = opus_duration(data);
            let t = &mut self.tracks[ti];
            // Never overlap the previous packet.
            let at = at.max(t.end);
            t.push(at, data, duration, true, &mut self.seq, chunk_ms);
        }
        Ok(())
    }

    /// Ends the segment being written (for every track) at `at_ms`.
    fn cut(&mut self, at_ms: i64) -> std::io::Result<()> {
        if let Some(start) = self.seg_start_ms {
            self.longest_segment_ms = self.longest_segment_ms.max(at_ms - start);
            self.last_segment_ms = at_ms - start;
        }
        for i in 0..self.tracks.len() {
            self.tracks[i].flush_run(&mut self.seq);
            // Every track's init, even one without samples yet (an audio stream that sends nothing): the recorder
            // uploads no segment until all init segments exist.
            self.write_init(i)?;
            if self.tracks[i].seg.is_empty() {
                continue;
            }
            let t = &mut self.tracks[i];
            let mut file = mp4::styp();
            file.append(&mut t.seg);
            let name = format!("#__{}__#segment_{:04}.m4s", t.id, t.next_number);
            t.next_number += 1;
            write_atomic(&self.dir.join(name), &file)?;
        }
        self.seg_start_ms = Some(at_ms);
        self.write_mpd(false)
    }

    fn write_init(&mut self, i: usize) -> std::io::Result<()> {
        let t = &self.tracks[i];
        if t.init_written {
            return Ok(());
        }
        let init = if t.video {
            let Some(v) = &t.vcfg else { return Ok(()) };
            mp4::init(Entry::Video(v), t.scale)
        } else {
            let a = OpusCfg {
                channels: self.cfg.audio_channels.clamp(1, 2) as u8,
                input_rate: self.cfg.audio_rate,
                pre_skip: OPUS_PRE_SKIP,
            };
            mp4::init(Entry::Opus(&a), t.scale)
        };
        write_atomic(&self.dir.join(format!("#__{}__#.init", t.id)), &init)?;
        self.tracks[i].init_written = true;
        Ok(())
    }

    /// Writes what is left: the last sample and the last segment, and the final MPD.
    pub fn finish(&mut self) -> std::io::Result<()> {
        let chunk_ms = self.cfg.chunk_ms;
        for t in &mut self.tracks {
            t.release_held(None, &mut self.seq, chunk_ms);
        }
        let end_ms = self
            .tracks
            .iter()
            .map(|t| (t.end * 1000 / t.scale as u64) as i64)
            .max()
            .unwrap_or(0);
        if self.tracks.iter().any(|t| !t.run.is_empty() || !t.seg.is_empty()) {
            self.cut(end_ms)?;
        }
        if self.available_at.is_some() {
            self.write_mpd(true)?;
        }
        Ok(())
    }

    fn duration_ms(&self) -> i64 {
        self.tracks.iter().map(|t| (t.end * 1000 / t.scale as u64) as i64).max().unwrap_or(0)
    }

    fn write_mpd(&self, last: bool) -> std::io::Result<()> {
        write_atomic(&self.dir.join("index.mpd"), self.mpd(last).as_bytes())
    }

    /// The MPD in the form FFmpeg 6.1's DASH muxer writes it: dynamic while
    /// recording, static (`last`) when the clip has ended.
    pub fn mpd(&self, last: bool) -> String {
        let dur_ms = self.duration_ms();
        let seg_ms = self.cfg.segment_ms as i64;
        let max_seg = self.longest_segment_ms.max(seg_ms);
        let mut m = String::new();
        m.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
        m.push_str("<MPD xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"\n");
        m.push_str("\txmlns=\"urn:mpeg:dash:schema:mpd:2011\"\n");
        m.push_str("\txmlns:xlink=\"http://www.w3.org/1999/xlink\"\n");
        m.push_str("\txsi:schemaLocation=\"urn:mpeg:DASH:schema:MPD:2011 http://standards.iso.org/ittf/PubliclyAvailableStandards/MPEG-DASH_schema_files/DASH-MPD.xsd\"\n");
        m.push_str("\tprofiles=\"urn:mpeg:dash:profile:isoff-live:2011\"\n");
        if last {
            m.push_str("\ttype=\"static\"\n");
            m.push_str(&format!("\tmediaPresentationDuration=\"{}\"\n", duration(dur_ms)));
        } else {
            m.push_str("\ttype=\"dynamic\"\n");
            m.push_str("\tminimumUpdatePeriod=\"PT500S\"\n");
            m.push_str(&format!("\tsuggestedPresentationDelay=\"PT{}S\"\n", self.last_segment_ms / 1000));
            if let Some(at) = self.available_at {
                m.push_str(&format!("\tavailabilityStartTime=\"{}\"\n", utc(at)));
            }
            m.push_str(&format!("\tpublishTime=\"{}\"\n", utc(std::time::SystemTime::now())));
        }
        m.push_str(&format!("\tmaxSegmentDuration=\"{}\"\n", duration(max_seg)));
        m.push_str(&format!("\tminBufferTime=\"{}\">\n", duration(2 * self.last_segment_ms.max(seg_ms))));
        m.push_str("\t<ProgramInformation>\n\t</ProgramInformation>\n");
        m.push_str("\t<ServiceDescription id=\"0\">\n\t</ServiceDescription>\n");
        m.push_str("\t<Period id=\"0\" start=\"PT0.0S\">\n");
        let template = format!(
            "\t\t\t\t<SegmentTemplate timescale=\"1000000\" duration=\"{}\" initialization=\"#__$RepresentationID$__#.init\" media=\"#__$RepresentationID$__#segment_$Number%04d$.m4s\" startNumber=\"1\">\n\t\t\t\t</SegmentTemplate>\n",
            seg_ms * 1000
        );
        for t in &self.tracks {
            let secs = dur_ms.max(1) as u64;
            if t.video {
                let bandwidth = if t.bytes > 0 { t.bytes * 8 * 1000 / secs } else { self.cfg.video_bitrate as u64 };
                let (w, h) = (self.cfg.width, self.cfg.height);
                let g = gcd(w, h).max(1);
                let codecs = t.vcfg.as_ref().map_or("avc1".to_string(), |v| {
                    let s = &v.sps;
                    format!("avc1.{:02x}{:02x}{:02x}", s.get(1).unwrap_or(&66), s.get(2).unwrap_or(&0), s.get(3).unwrap_or(&30))
                });
                m.push_str(&format!(
                    "\t\t<AdaptationSet id=\"{id}\" contentType=\"video\" startWithSAP=\"1\" segmentAlignment=\"true\" bitstreamSwitching=\"true\" frameRate=\"{fps}/1\" maxWidth=\"{w}\" maxHeight=\"{h}\" par=\"{pw}:{ph}\">\n",
                    id = t.id,
                    fps = self.cfg.frame_rate,
                    pw = w / g,
                    ph = h / g
                ));
                m.push_str(&format!(
                    "\t\t\t<Representation id=\"{id}\" mimeType=\"video/mp4\" codecs=\"{codecs}\" bandwidth=\"{bandwidth}\" width=\"{w}\" height=\"{h}\" sar=\"1:1\">\n",
                    id = t.id
                ));
            } else {
                let bandwidth = if t.bytes > 0 { t.bytes * 8 * 1000 / secs } else { self.cfg.audio_bitrate as u64 };
                m.push_str(&format!(
                    "\t\t<AdaptationSet id=\"{id}\" contentType=\"audio\" startWithSAP=\"1\" segmentAlignment=\"true\" bitstreamSwitching=\"true\">\n",
                    id = t.id
                ));
                m.push_str(&format!(
                    "\t\t\t<Representation id=\"{id}\" mimeType=\"audio/mp4\" codecs=\"opus\" bandwidth=\"{bandwidth}\" audioSamplingRate=\"{rate}\">\n",
                    id = t.id,
                    rate = OPUS_TIMESCALE
                ));
                m.push_str(&format!(
                    "\t\t\t\t<AudioChannelConfiguration schemeIdUri=\"urn:mpeg:dash:23003:3:audio_channel_configuration:2011\" value=\"{}\" />\n",
                    self.cfg.audio_channels.clamp(1, 2)
                ));
            }
            m.push_str(&template);
            m.push_str("\t\t\t</Representation>\n\t\t</AdaptationSet>\n");
        }
        m.push_str("\t</Period>\n</MPD>\n");
        m
    }
}

/// `PT[nH][nM]n.nS` as FFmpeg writes it.
fn duration(ms: i64) -> String {
    let ms = ms.max(0);
    let (h, m) = (ms / 3_600_000, ms / 60_000 % 60);
    let s = ms % 60_000;
    let mut out = String::from("PT");
    if h > 0 {
        out.push_str(&format!("{h}H"));
    }
    if h > 0 || m > 0 {
        out.push_str(&format!("{m}M"));
    }
    out.push_str(&format!("{}.{}S", s / 1000, s % 1000 / 100));
    out
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` (UTC), as FFmpeg's format_date writes it.
fn utc(t: std::time::SystemTime) -> String {
    let d = t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let (secs, ms) = (d.as_secs() as i64, d.subsec_millis());
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{ms:03}Z", rem / 3600, rem / 60 % 60, rem % 60)
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(data)?;
    f.flush()?;
    drop(f);
    std::fs::rename(&tmp, path)
}

/// NAL units of an Annex-B access unit, without start codes.
pub fn nal_units(au: &[u8]) -> Vec<&[u8]> {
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
            end -= 1;
        }
        if end > s {
            out.push(&au[s..end]);
        }
    }
    out
}

fn parameter_sets(au: &[u8]) -> (Option<&[u8]>, Option<&[u8]>) {
    let nals = nal_units(au);
    (nals.iter().copied().find(|n| n[0] & 0x1f == 7), nals.iter().copied().find(|n| n[0] & 0x1f == 8))
}

/// Annex-B to 4-byte length-prefixed NAL units (access unit delimiters dropped).
fn avcc(au: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(au.len() + 16);
    for n in nal_units(au) {
        if n[0] & 0x1f == 9 {
            continue;
        }
        out.extend_from_slice(&(n.len() as u32).to_be_bytes());
        out.extend_from_slice(n);
    }
    out
}

/// Samples (48 kHz) in an Opus packet, from its TOC byte (RFC 6716 3.1).
pub fn opus_duration(p: &[u8]) -> u32 {
    let Some(&toc) = p.first() else { return 960 };
    let config = toc >> 3;
    let frame = match config {
        0..=11 => [480, 960, 1920, 2880][(config % 4) as usize],
        12..=15 => [480, 960][(config % 2) as usize],
        _ => [120, 240, 480, 960][(config % 4) as usize],
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => p.get(1).map_or(1, |c| (c & 0x3f).max(1) as u32),
    };
    frame * frames
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("umfula-cmaf-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn key_au() -> Vec<u8> {
        [&[0, 0, 0, 1, 0x67, 0x64, 0, 0x33, 0xac][..], &[0, 0, 0, 1, 0x68, 0xee][..], &[0, 0, 0, 1, 0x65, 1, 2, 3][..]].concat()
    }

    #[test]
    fn opus_durations() {
        assert_eq!(opus_duration(&[0xfc]), 960); // CELT 20 ms, one frame
        assert_eq!(opus_duration(&[8 << 3 | 1]), 960); // SILK 10 ms, two frames
        assert_eq!(opus_duration(&[(19 << 3) | 3, 3]), 960 * 3);
        assert_eq!(opus_duration(&[]), 960);
    }

    #[test]
    fn durations_like_ffmpeg() {
        assert_eq!(duration(2_400), "PT2.4S");
        assert_eq!(duration(4_000), "PT4.0S");
        assert_eq!(duration(65_250), "PT1M5.2S");
        assert_eq!(duration(3_600_000 + 1_000), "PT1H0M1.0S");
    }

    #[test]
    fn segments_cut_at_key_frames_and_files_are_complete() {
        let dir = tmpdir("cut");
        let cfg = Config {
            has_video: true,
            has_audio: true,
            width: 640,
            height: 360,
            frame_rate: 10,
            audio_rate: 16_000,
            audio_channels: 1,
            segment_ms: 1000,
            ..Default::default()
        };
        let mut w = Writer::new(&dir, cfg).unwrap();
        // 2.5 s of video at 10 fps with a key frame every 500 ms, Opus every 20 ms.
        for i in 0..25i64 {
            let key = i % 5 == 0;
            let au = if key { key_au() } else { vec![0, 0, 0, 1, 0x41, 9, 9] };
            w.write(true, &au, i * 9000, key).unwrap();
            for k in 0..5i64 {
                w.write(false, &[0xfc, 1, 2], (i * 100 + k * 20) * 16, true).unwrap();
            }
        }
        w.finish().unwrap();
        let mut names: Vec<String> =
            std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "#__0__#.init",
                "#__0__#segment_0001.m4s",
                "#__0__#segment_0002.m4s",
                "#__0__#segment_0003.m4s",
                "#__1__#.init",
                "#__1__#segment_0001.m4s",
                "#__1__#segment_0002.m4s",
                "#__1__#segment_0003.m4s",
                "index.mpd"
            ]
        );
        // Segment 1 of the video: 10 frames (0-900 ms), the cut is at the key frame at 1000 ms.
        let seg = std::fs::read(dir.join("#__0__#segment_0001.m4s")).unwrap();
        let tops: Vec<String> = crate::mp4::tests::boxes(&seg).into_iter().map(|(t, _)| t).collect();
        assert_eq!(tops, ["styp", "moof", "mdat"]);
        let i = seg.windows(4).position(|x| x == b"trun").unwrap();
        assert_eq!(u32::from_be_bytes(seg[i + 8..i + 12].try_into().unwrap()), 10);
        let mpd = std::fs::read_to_string(dir.join("index.mpd")).unwrap();
        assert!(mpd.contains(r##"initialization="#__$RepresentationID$__#.init" media="#__$RepresentationID$__#segment_$Number%04d$.m4s" startNumber="1""##));
        assert!(mpd.contains("codecs=\"avc1.640033\"") && mpd.contains("codecs=\"opus\""));
        assert!(mpd.contains("type=\"static\"") && mpd.contains("mediaPresentationDuration=\"PT2.5S\""), "{mpd}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mpd_is_dynamic_while_recording() {
        let dir = tmpdir("dynamic");
        let cfg = Config { has_video: true, width: 640, height: 360, frame_rate: 10, segment_ms: 1000, ..Default::default() };
        let mut w = Writer::new(&dir, cfg).unwrap();
        for i in 0..15i64 {
            let key = i % 5 == 0;
            let au = if key { key_au() } else { vec![0, 0, 0, 1, 0x41, 9] };
            w.write(true, &au, i * 9000, key).unwrap();
        }
        let live = std::fs::read_to_string(dir.join("index.mpd")).unwrap();
        assert!(live.contains("type=\"dynamic\"") && live.contains("minimumUpdatePeriod=\"PT500S\""), "{live}");
        assert!(live.contains("availabilityStartTime=\"20") && live.contains("publishTime=\"20"));
        assert!(!live.contains("mediaPresentationDuration"));
        w.finish().unwrap();
        let done = std::fs::read_to_string(dir.join("index.mpd")).unwrap();
        assert!(done.contains("type=\"static\"") && !done.contains("availabilityStartTime"), "{done}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn utc_dates() {
        let at = |s: u64| std::time::UNIX_EPOCH + std::time::Duration::from_millis(s);
        assert_eq!(utc(at(0)), "1970-01-01T00:00:00.000Z");
        assert_eq!(utc(at(951_782_400_123)), "2000-02-29T00:00:00.123Z");
        assert_eq!(utc(at(1_796_178_175_549)), "2026-12-02T02:22:55.549Z");
    }

    #[test]
    fn silent_audio_track_still_gets_its_init() {
        let dir = tmpdir("silent");
        let cfg = Config {
            has_video: true,
            has_audio: true,
            width: 640,
            height: 360,
            frame_rate: 10,
            audio_rate: 16_000,
            audio_channels: 1,
            segment_ms: 1000,
            ..Default::default()
        };
        let mut w = Writer::new(&dir, cfg).unwrap();
        for i in 0..15i64 {
            let key = i % 5 == 0;
            let au = if key { key_au() } else { vec![0, 0, 0, 1, 0x41, 9] };
            w.write(true, &au, i * 9000, key).unwrap();
        }
        assert!(dir.join("#__1__#.init").exists(), "audio init after the first segment");
        assert!(!dir.join("#__1__#segment_0001.m4s").exists(), "no audio segments without audio");
        w.finish().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chunks_make_several_fragments() {
        let dir = tmpdir("chunk");
        let cfg = Config { has_video: true, width: 640, height: 360, frame_rate: 10, segment_ms: 4000, chunk_ms: 300, ..Default::default() };
        let mut w = Writer::new(&dir, cfg).unwrap();
        for i in 0..10i64 {
            let key = i == 0;
            let au = if key { key_au() } else { vec![0, 0, 0, 1, 0x41, 9] };
            w.write(true, &au, i * 9000, key).unwrap();
        }
        w.finish().unwrap();
        let seg = std::fs::read(dir.join("#__0__#segment_0001.m4s")).unwrap();
        let moofs = crate::mp4::tests::boxes(&seg).into_iter().filter(|(t, _)| t == "moof").count();
        assert_eq!(moofs, 4, "3 frames per 300 ms chunk, 10 frames");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
