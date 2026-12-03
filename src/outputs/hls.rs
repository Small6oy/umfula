//! HLS output: the stream as Low-Latency HLS over plain HTTP, with no
//! re-encoding. For browsers and players where WebRTC cannot get through
//! (no UDP to umfula, a proxy in between) and for iPhones and Apple TVs,
//! which play HLS natively.
//!
//! Adding an HLS client gives it a player page (`/hls/<id>`) and a playlist
//! (`/hls/<id>/index.m3u8`). Nothing runs until someone asks for them: the
//! first request starts one muxer for the client (one stream subscription),
//! shared by everyone watching it, and the muxer stops once nobody has asked
//! for anything for `IDLE`.
//!
//! Segments are fragmented MP4 and start at key frames, so a segment is one
//! group of pictures and the target duration follows the camera's key-frame
//! interval. Parts of about half a second (LL-HLS) keep the delay near a
//! second or two in players that support them (hls.js, Safari); others play
//! whole segments, further behind. Video is H.265 unless the client asks for
//! H.264 (`/hls/<stream>@h264` for a stream's own player); a camera that
//! sends the other codec is converted. Audio is AAC (converted if needed).
//!
//! The first segment closes as soon as the cached frames (everything since
//! the camera's last key frame) have been muxed and it holds a second, so
//! the first playlist does not wait for the camera's next key frame. The
//! next segment then starts without a key frame, once.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;
use tracing::{debug, info};

use super::fmp4::{self, AUDIO_ID, Run, VIDEO_ID, VIDEO_RATE};
use super::video::{self, Timeline};
use crate::clients::ClientConfig;
use crate::hub::{Codec, Hub, Item, Track};

/// A muxer nobody asked anything of for this long stops.
const IDLE: Duration = Duration::from_secs(30);
/// Parts are at most this long (seconds).
const PART_TARGET: f64 = 0.5;
/// A key frame starts a new segment once the open one is at least this long.
const MIN_SEGMENT: u64 = VIDEO_RATE as u64;
/// Whole segments kept for players that are behind.
const KEEP_SEGMENTS: usize = 8;
/// Parts are listed for this many of the newest segments (the open one included).
const PART_SEGMENTS: usize = 3;
/// How long a request may wait for media that is not there yet.
const WAIT: Duration = Duration::from_secs(15);

pub struct Hls {
    hub: Arc<Hub>,
    clients: Mutex<HashMap<String, Entry>>,
}

struct Entry {
    cfg: ClientConfig,
    session: Option<Arc<Session>>,
}

/// Why a request has no answer, with the HTTP status.
pub struct Refused(pub u16, pub String);

impl Hls {
    pub fn new(hub: Arc<Hub>) -> Arc<Self> {
        Arc::new(Self { hub, clients: Mutex::new(HashMap::new()) })
    }

    /// Adding the client: the page and playlist now exist. Nothing runs.
    pub fn start(&self, c: &ClientConfig) {
        let mut map = self.clients.lock().unwrap();
        if let Some(old) = map.insert(c.id.clone(), Entry { cfg: c.clone(), session: None })
            && let Some(s) = old.session
        {
            s.stop();
        }
    }

    pub fn stop(&self, id: &str) {
        if let Some(e) = self.clients.lock().unwrap().remove(id)
            && let Some(s) = e.session
        {
            s.stop();
        }
    }

    /// Every stream has a player of its own, under the stream's name:
    /// nothing has to be added first. Made the first time it is asked for.
    /// `<stream>@<format>` is the same with a format of its own, e.g.
    /// `entrance-cam@h264` for browsers without H.265.
    fn ensure(&self, id: &str) {
        let mut map = self.clients.lock().unwrap();
        if map.contains_key(id) {
            return;
        }
        let (stream, format) = match id.split_once('@') {
            Some((s, f)) if crate::convert::Want::parse(f).is_ok() => (s, Some(f.to_string())),
            Some(_) => return,
            None => (id, None),
        };
        if self.hub.get(stream).is_some() {
            let cfg = ClientConfig { id: id.to_string(), name: id.to_string(), format, ..ClientConfig::for_stream(stream, "hls") };
            map.insert(id.to_string(), Entry { cfg, session: None });
        }
    }

    /// The client's name and stream.
    pub fn name(&self, id: &str) -> Option<(String, String)> {
        self.ensure(id);
        self.clients.lock().unwrap().get(id).map(|e| (e.cfg.name.clone(), e.cfg.stream.clone()))
    }

    pub fn status(&self, id: &str) -> Value {
        let map = self.clients.lock().unwrap();
        let session = map.get(id).and_then(|e| e.session.clone());
        let (viewers, error) = match &session {
            Some(s) => (s.viewers(), s.error.lock().unwrap().clone()),
            None => (Vec::new(), None),
        };
        json!({
            "page": format!("/hls/{id}"),
            "playlist": format!("/hls/{id}/index.m3u8"),
            "running": session.is_some(),
            "viewers": viewers,
            "error": error,
        })
    }

    /// The client's muxer, started on the first request.
    fn session(self: &Arc<Self>, id: &str, from: IpAddr) -> Result<Arc<Session>, Refused> {
        self.ensure(id);
        let mut map = self.clients.lock().unwrap();
        let e = map.get_mut(id).ok_or_else(|| Refused(404, "no stream or HLS client with this name".into()))?;
        if let Some(s) = &e.session
            && !s.ended()
        {
            s.touch(from);
            return Ok(s.clone());
        }
        let s = Arc::new(Session::new());
        s.touch(from);
        e.session = Some(s.clone());
        let (this, cfg, sess) = (self.clone(), e.cfg.clone(), s.clone());
        let task = tokio::spawn(async move {
            let why = match run(&this.hub, &cfg, &sess).await {
                Ok(()) => None,
                Err(e) => Some(format!("{e:#}")),
            };
            match &why {
                Some(w) => info!(client = %cfg.name, "HLS stopped: {w}"),
                None => debug!(client = %cfg.name, "HLS idle, stopped"),
            }
            *sess.error.lock().unwrap() = why;
            sess.end();
            let mut map = this.clients.lock().unwrap();
            if let Some(e) = map.get_mut(&cfg.id)
                && e.session.as_ref().is_some_and(|s| Arc::ptr_eq(s, &sess))
                // Keep a failed session briefly so the page can show why.
                && sess.error.lock().unwrap().is_none()
            {
                e.session = None;
            }
        });
        *s.task.lock().unwrap() = Some(task.abort_handle());
        info!(client = %e.cfg.name, viewer = %from, "HLS starting");
        Ok(s)
    }

    pub async fn playlist(self: &Arc<Self>, id: &str, from: IpAddr, msn: Option<u64>, part: Option<usize>) -> Result<String, Refused> {
        let s = self.session(id, from)?;
        s.wait(|m| m.has_media()).await?;
        if let Some(msn) = msn {
            let open = s.muxer.lock().unwrap().open_msn();
            if msn > open + 1 {
                return Err(Refused(400, "_HLS_msn is too far ahead".into()));
            }
            // Blocking reload: hold until that segment (or part) exists.
            let _ = s.wait(|m| m.reached(msn, part)).await;
        }
        let m = s.muxer.lock().unwrap();
        Ok(m.playlist())
    }

    pub async fn init(self: &Arc<Self>, id: &str, from: IpAddr) -> Result<Bytes, Refused> {
        let s = self.session(id, from)?;
        s.wait(|m| m.init.is_some()).await?;
        Ok(s.muxer.lock().unwrap().init.clone().unwrap_or_default())
    }

    /// `s<msn>.m4s` (a whole segment) or `p<msn>.<part>.m4s` (one part).
    pub async fn media(self: &Arc<Self>, id: &str, from: IpAddr, file: &str) -> Result<Bytes, Refused> {
        let missing = || Refused(404, "no such segment (gone, or not made yet)".into());
        let name = file.strip_suffix(".m4s").ok_or_else(missing)?;
        let s = self.session(id, from)?;
        if let Some(n) = name.strip_prefix('s') {
            let msn: u64 = n.parse().map_err(|_| missing())?;
            return s.muxer.lock().unwrap().segment(msn).ok_or_else(missing);
        }
        let (msn, part) = name.strip_prefix('p').and_then(|n| n.split_once('.')).ok_or_else(missing)?;
        let (msn, part): (u64, usize) = (msn.parse().map_err(|_| missing())?, part.parse().map_err(|_| missing())?);
        {
            let m = s.muxer.lock().unwrap();
            if msn > m.open_msn() + 1 {
                return Err(missing());
            }
        }
        // A part named in a preload hint is asked for before it exists.
        let _ = s.wait(|m| m.reached(msn, Some(part))).await;
        s.muxer.lock().unwrap().part(msn, part).ok_or_else(missing)
    }
}

/// One running muxer for a client, shared by its viewers.
struct Session {
    muxer: Mutex<Muxer>,
    /// Bumped whenever the muxer has something new; requests wait on it.
    progress: watch::Sender<u64>,
    seen: Mutex<HashMap<IpAddr, (Instant, Instant)>>,
    last: Mutex<Instant>,
    error: Mutex<Option<String>>,
    task: Mutex<Option<tokio::task::AbortHandle>>,
}

impl Session {
    fn new() -> Self {
        Self {
            muxer: Mutex::new(Muxer::new(4)),
            progress: watch::channel(0).0,
            seen: Mutex::new(HashMap::new()),
            last: Mutex::new(Instant::now()),
            error: Mutex::new(None),
            task: Mutex::new(None),
        }
    }

    fn touch(&self, from: IpAddr) {
        let now = Instant::now();
        *self.last.lock().unwrap() = now;
        self.seen.lock().unwrap().entry(from).and_modify(|e| e.1 = now).or_insert((now, now));
    }

    fn idle(&self) -> bool {
        self.last.lock().unwrap().elapsed() > IDLE
    }

    fn viewers(&self) -> Vec<Value> {
        let mut seen = self.seen.lock().unwrap();
        seen.retain(|_, (_, last)| last.elapsed() < Duration::from_secs(10));
        seen.iter().map(|(ip, (first, _))| json!({ "from": ip.to_string(), "secs": first.elapsed().as_secs() })).collect()
    }

    fn stop(&self) {
        if let Some(t) = self.task.lock().unwrap().take() {
            t.abort();
        }
        self.end();
    }

    fn end(&self) {
        self.muxer.lock().unwrap().ended = true;
        self.progress.send_modify(|n| *n += 1);
    }

    fn ended(&self) -> bool {
        self.muxer.lock().unwrap().ended
    }

    fn bump(&self) {
        self.progress.send_modify(|n| *n += 1);
    }

    /// Waits until `ready` holds (or the muxer ends, or `WAIT` passes).
    async fn wait(&self, ready: impl Fn(&Muxer) -> bool) -> Result<(), Refused> {
        let mut rx = self.progress.subscribe();
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            {
                let m = self.muxer.lock().unwrap();
                if ready(&m) {
                    return Ok(());
                }
                if m.ended {
                    let why = self.error.lock().unwrap().clone().unwrap_or_else(|| "stopped".into());
                    return Err(Refused(502, why));
                }
            }
            if tokio::time::timeout_at(deadline, rx.changed()).await.is_err() {
                return Err(Refused(504, "no video from the stream yet".into()));
            }
        }
    }
}

/// Feeds the stream into the client's muxer until nobody is watching.
async fn run(hub: &Hub, cfg: &ClientConfig, s: &Session) -> anyhow::Result<()> {
    let label = format!("HLS: {}", cfg.name);
    // The client's codec (H.265 unless it asked for H.264) and AAC: anything else comes from a conversion.
    let mut sub = hub
        .subscribe_want(&cfg.stream, &cfg.want(), SocketAddr::from(([127, 0, 0, 1], 0)), &label)
        .await
        .ok_or_else(|| anyhow::anyhow!("no stream {}", cfg.stream))?;
    let info = match sub.stream.info_now() {
        Some(i) => i,
        None => sub.wait_info(Duration::from_secs(14)).await.ok_or_else(|| {
            let why = sub.stream.snapshot().last_error.unwrap_or_default();
            anyhow::anyhow!("{} did not answer{}", sub.stream.name, if why.is_empty() { String::new() } else { format!(": {why}") })
        })?,
    };
    let (vi, vtrack) = video::video_track(&info).ok_or_else(|| anyhow::anyhow!("{} has no video", cfg.stream))?;
    let codec = vtrack.codec;
    let mut params = video::param_sets(vtrack);
    let audio = info.tracks.iter().enumerate().find_map(|(i, t)| aac(t).map(|a| (i, a)));
    let target = sub
        .stream
        .key_interval()
        .map(|d| (d.as_secs_f64() + 0.5).ceil() as u32)
        .unwrap_or(4)
        .clamp(2, 12);
    *s.muxer.lock().unwrap() = Muxer::new(target);
    debug!(client = %cfg.name, target, audio = audio.is_some(), "HLS muxer");

    let mut backlog: VecDeque<Arc<Item>> = sub.start_live_full().into();
    let (mut vclock, mut aclock) = (Timeline::default(), Timeline::default());
    let mut started = false;
    let mut last_video: u64 = 0;
    let mut audio_offset: Option<u64> = None;
    let mut check = tokio::time::interval(Duration::from_secs(5));
    loop {
        let item = match backlog.pop_front() {
            Some(i) => Ok(i),
            None => {
                // The cache is muxed: the first segment may close now.
                s.muxer.lock().unwrap().caught_up = true;
                tokio::select! {
                r = sub.rx.recv() => r,
                _ = check.tick() => {
                    if s.idle() {
                        return Ok(());
                    }
                    continue;
                }
                }
            }
        };
        let item = match item {
            Ok(i) => i,
            Err(RecvError::Lagged(n)) => {
                sub.client.dropped.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                s.muxer.lock().unwrap().lost();
                continue;
            }
            Err(RecvError::Closed) => anyhow::bail!("stream ended"),
        };
        let Item::Frame { track, timestamp, key, data } = &*item else { continue };
        if *track == vi {
            if !started {
                if !key {
                    continue;
                }
                // Parameter sets from the SDP, else from the key frame itself.
                let (vps_t, sps_t, pps_t) = if codec == Codec::H265 { (32, 33, 34) } else { (0, 7, 8) };
                let has = |ps: &[Vec<u8>], t| ps.iter().any(|p| video::nal_type(codec, p) == t);
                if !has(&params, sps_t) || !has(&params, pps_t) || (codec == Codec::H265 && !has(&params, vps_t)) {
                    params = crate::rtp::nal_units(data)
                        .into_iter()
                        .filter(|n| [vps_t, sps_t, pps_t].contains(&video::nal_type(codec, n)) && video::nal_type(codec, n) != 0)
                        .map(<[u8]>::to_vec)
                        .collect();
                }
                let find = |t| params.iter().find(|p| video::nal_type(codec, p) == t).cloned();
                let (Some(sps), Some(pps)) = (find(sps_t), find(pps_t)) else {
                    anyhow::bail!("{} gives no {} parameter sets", cfg.stream, if codec == Codec::H265 { "H.265" } else { "H.264" });
                };
                let (hevc, (width, height)) = if codec == Codec::H265 {
                    let vps = find(vps_t).ok_or_else(|| anyhow::anyhow!("{} gives no H.265 VPS", cfg.stream))?;
                    let info = crate::h264::h265_sps(&sps).ok_or_else(|| anyhow::anyhow!("{}: unreadable H.265 SPS", cfg.stream))?;
                    let size = (info.width, info.height);
                    (Some((vps, info)), size)
                } else {
                    (None, crate::h264::sps_size(&sps).unwrap_or((1920, 1080)))
                };
                let init = fmp4::init(&fmp4::Video { hevc, sps, pps, width, height }, audio.as_ref().map(|(_, a)| a));
                s.muxer.lock().unwrap().init = Some(Bytes::from(init));
                started = true;
            }
            let t = vclock.map(*timestamp);
            last_video = t;
            // hvc1: the parameter sets are in the init segment, not the samples.
            let stripped;
            let data = if codec == Codec::H265 {
                stripped = without_params(data);
                &stripped[..]
            } else {
                &data[..]
            };
            if s.muxer.lock().unwrap().video(t, data, *key) {
                s.bump();
            }
            use std::sync::atomic::Ordering::Relaxed;
            sub.client.frames.fetch_add(1, Relaxed);
            sub.client.bytes.fetch_add(data.len() as u64, Relaxed);
            sub.client.playing.store(true, Relaxed);
        } else if let Some((ai, a)) = &audio
            && *track == *ai
            && started
        {
            let rate = a.rate as u64;
            // Audio starts where the video is when its first frame arrives.
            let offset = *audio_offset.get_or_insert(last_video * rate / VIDEO_RATE as u64);
            let t = aclock.map(*timestamp) + offset;
            s.muxer.lock().unwrap().audio(t, data);
        }
    }
}

/// A frame (4-byte length-prefixed H.265 NAL units) without its VPS, SPS and PPS.
fn without_params(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    for nal in crate::rtp::nal_units(data) {
        if !matches!(video::nal_type(Codec::H265, nal), 32..=34) {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }
    }
    out
}

/// AAC audio described by the SDP (mpeg4-generic with a config).
fn aac(t: &Track) -> Option<fmp4::Audio> {
    if t.is_video() || t.codec != Codec::Aac {
        return None;
    }
    let fmtp = t.fmtp.as_deref()?;
    let hex = fmtp.split(';').find_map(|p| {
        let (k, v) = p.trim().split_once('=')?;
        k.trim().eq_ignore_ascii_case("config").then(|| v.trim().to_string())
    })?;
    let config: Vec<u8> = (0..hex.len() / 2).filter_map(|i| u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()).collect();
    if config.len() < 2 {
        return None;
    }
    let channels = t.rtpmap.as_deref().and_then(|r| r.split('/').nth(2)).and_then(|c| c.parse().ok()).unwrap_or(1);
    Some(fmp4::Audio { rate: t.clock_rate, channels, config })
}

struct Part {
    duration: f64,
    independent: bool,
    data: Bytes,
}

struct Segment {
    msn: u64,
    parts: Vec<Part>,
    done: bool,
}

impl Segment {
    fn duration(&self) -> f64 {
        self.parts.iter().map(|p| p.duration).sum()
    }

    /// Starts with a key frame.
    #[cfg(test)]
    fn independent(&self) -> bool {
        self.parts.first().is_some_and(|p| p.independent)
    }
}

/// Cuts the stream into parts and segments. Pure: fed with timestamps, no I/O.
struct Muxer {
    target: u32,
    init: Option<Bytes>,
    ended: bool,
    seq: u32,
    segments: VecDeque<Segment>,
    /// The frame waiting for the next one, which gives its duration.
    pending_video: Option<(u64, Bytes, bool)>,
    pending_audio: Option<(u64, Bytes)>,
    video_run: Run,
    audio_run: Run,
    part_independent: bool,
    segment_start: u64,
    /// After lost frames: wait for a key frame and start a new segment.
    need_key: bool,
    /// The cached frames are all in: the first segment may close early.
    caught_up: bool,
    /// The first segment was closed early (once per muxer).
    quick_done: bool,
}

impl Muxer {
    fn new(target: u32) -> Self {
        Self {
            target,
            init: None,
            ended: false,
            seq: 0,
            segments: VecDeque::new(),
            pending_video: None,
            pending_audio: None,
            video_run: Run::default(),
            audio_run: Run::default(),
            part_independent: false,
            segment_start: 0,
            need_key: true,
            caught_up: false,
            quick_done: false,
        }
    }

    fn open_msn(&self) -> u64 {
        self.segments.back().map_or(0, |s| s.msn)
    }

    /// A whole segment exists: players without LL-HLS support need one to start.
    fn has_media(&self) -> bool {
        self.segments.iter().any(|s| s.done)
    }

    /// Whether segment `msn` is complete, or (with `part`) has that part.
    fn reached(&self, msn: u64, part: Option<usize>) -> bool {
        self.segments.iter().any(|s| s.msn > msn)
            || self.segments.iter().any(|s| s.msn == msn && (s.done || part.is_some_and(|p| s.parts.len() > p)))
    }

    /// Frames were lost: what is pending is dropped and the next segment
    /// starts at a key frame.
    fn lost(&mut self) {
        self.close_part();
        self.pending_video = None;
        self.pending_audio = None;
        self.need_key = true;
    }

    /// Adds a video frame (AVCC, 90 kHz time). True when a part was finished.
    fn video(&mut self, t: u64, data: &[u8], key: bool) -> bool {
        // Nothing is kept until a key frame (at the start and after a loss).
        if self.need_key && self.pending_video.is_none() && !key {
            return false;
        }
        let mut finished = false;
        if let Some((pt, pdata, pkey)) = self.pending_video.take() {
            let duration = t.saturating_sub(pt).clamp(1, 5 * VIDEO_RATE as u64) as u32;
            finished = self.add_video(pt, &pdata, pkey, duration);
        }
        self.pending_video = Some((t, Bytes::copy_from_slice(data), key));
        finished
    }

    fn add_video(&mut self, t: u64, data: &[u8], key: bool, duration: u32) -> bool {
        let before = self.seq;
        let target = self.target as u64 * VIDEO_RATE as u64;
        let in_segment = t.saturating_sub(self.segment_start);
        let in_part = self.video_run.duration();
        if self.need_key || self.segments.is_empty() {
            // First frame, or the first after a loss: always a key frame here.
            self.close_part();
            self.new_segment(t);
            self.need_key = false;
        } else if key && in_segment >= MIN_SEGMENT {
            self.close_part();
            self.new_segment(t);
        } else if !self.quick_done && self.caught_up && self.segments.len() == 1 && in_segment >= MIN_SEGMENT {
            // The first playlist needs a whole segment: close the first one
            // now instead of at the camera's next key frame.
            self.close_part();
            self.new_segment(t);
            self.quick_done = true;
        } else if in_segment + duration as u64 > target {
            // A key-frame interval longer than the target: cut without one.
            self.close_part();
            self.new_segment(t);
        } else if key || in_part + duration as u64 > (PART_TARGET * VIDEO_RATE as f64) as u64 {
            self.close_part();
        }
        if self.video_run.is_empty() {
            self.part_independent = key;
        }
        self.video_run.push(t, data, duration, key);
        self.seq != before
    }

    fn audio(&mut self, t: u64, data: &[u8]) {
        if self.segments.is_empty() {
            return;
        }
        if let Some((pt, pdata)) = self.pending_audio.take() {
            let duration = t.saturating_sub(pt).clamp(1, 48_000) as u32;
            self.audio_run.push(pt, &pdata, duration, true);
        }
        self.pending_audio = Some((t, Bytes::copy_from_slice(data)));
    }

    fn new_segment(&mut self, t: u64) {
        let msn = match self.segments.back_mut() {
            Some(open) => {
                open.done = true;
                open.msn + 1
            }
            None => 0,
        };
        self.segments.push_back(Segment { msn, parts: Vec::new(), done: false });
        while self.segments.len() > KEEP_SEGMENTS + 1 {
            self.segments.pop_front();
        }
        self.segment_start = t;
    }

    fn close_part(&mut self) {
        if self.video_run.is_empty() {
            return;
        }
        let duration = self.video_run.duration() as f64 / VIDEO_RATE as f64;
        self.seq += 1;
        let data = fmp4::fragment(self.seq, &[(VIDEO_ID, &self.video_run), (AUDIO_ID, &self.audio_run)]);
        self.video_run = Run::default();
        self.audio_run = Run::default();
        if let Some(open) = self.segments.back_mut() {
            open.parts.push(Part { duration, independent: self.part_independent, data: Bytes::from(data) });
        }
    }

    fn segment(&self, msn: u64) -> Option<Bytes> {
        let s = self.segments.iter().find(|s| s.msn == msn && s.done)?;
        let mut out = Vec::with_capacity(s.parts.iter().map(|p| p.data.len()).sum());
        s.parts.iter().for_each(|p| out.extend_from_slice(&p.data));
        Some(Bytes::from(out))
    }

    fn part(&self, msn: u64, part: usize) -> Option<Bytes> {
        self.segments.iter().find(|s| s.msn == msn)?.parts.get(part).map(|p| p.data.clone())
    }

    fn playlist(&self) -> String {
        use std::fmt::Write;
        let mut o = String::with_capacity(2048);
        let first = self.segments.front().map_or(0, |s| s.msn);
        let _ = write!(
            o,
            "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:{}\n\
             #EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK={:.3}\n\
             #EXT-X-PART-INF:PART-TARGET={:.3}\n#EXT-X-MEDIA-SEQUENCE:{first}\n#EXT-X-MAP:URI=\"init.mp4\"\n",
            self.target,
            PART_TARGET * 3.0,
            PART_TARGET
        );
        let with_parts = self.segments.len().saturating_sub(PART_SEGMENTS);
        for (i, s) in self.segments.iter().enumerate() {
            if i > 0 && !self.segments[i - 1].done {
                break;
            }
            if i >= with_parts {
                for (n, p) in s.parts.iter().enumerate() {
                    let _ = writeln!(
                        o,
                        "#EXT-X-PART:DURATION={:.5},URI=\"p{}.{n}.m4s\"{}",
                        p.duration,
                        s.msn,
                        if p.independent { ",INDEPENDENT=YES" } else { "" }
                    );
                }
            }
            if s.done {
                let _ = write!(o, "#EXTINF:{:.5},\ns{}.m4s\n", s.duration(), s.msn);
            } else {
                let _ = writeln!(o, "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"p{}.{}.m4s\"", s.msn, s.parts.len());
            }
        }
        o
    }
}

/// The player page for one client.
/// The poster is a snapshot, so the page shows a picture before the video starts.
pub fn page(id: &str, name: &str, poster: Option<&str>) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    PAGE.replace("{{ID}}", &esc(id)).replace("{{NAME}}", &esc(name)).replace("{{POSTER}}", &esc(poster.unwrap_or("")))
}

const PAGE: &str = include_str!("../../assets/hls.html");
/// hls.js 1.7.4 light build (Apache-2.0), for browsers without native HLS.
pub const HLS_JS: &[u8] = include_bytes!("../../assets/hls.light.min.js");

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(m: &mut Muxer, secs: f64, fps: u64, gop: u64) {
        let frames = (secs * fps as f64) as u64;
        for i in 0..frames {
            m.video(i * 90_000 / fps, &[0, 0, 0, 1, 0x41], i % (gop * fps) == 0);
            m.audio(i * 16_000 / fps, b"aa");
        }
    }

    #[test]
    fn first_segment_closes_early_once_the_cache_is_in() {
        // A 10 s key-frame interval: the first playlist would wait for the next key frame.
        let mut m = Muxer::new(4);
        m.caught_up = true;
        feed(&mut m, 3.0, 20, 10);
        let done: Vec<f64> = m.segments.iter().filter(|s| s.done).map(Segment::duration).collect();
        assert_eq!(done.len(), 1, "only the first segment closes early");
        assert!((1.0..1.2).contains(&done[0]), "{done:?}");
        assert!(m.has_media());
        // Before the cache is in, nothing closes early.
        let mut m = Muxer::new(4);
        feed(&mut m, 3.0, 20, 10);
        assert!(!m.has_media());
    }

    #[test]
    fn h265_frames_lose_their_parameter_sets() {
        let nal = |t: u8, len: usize| {
            let mut v = (len as u32 + 2).to_be_bytes().to_vec();
            v.extend_from_slice(&[t << 1, 1]);
            v.extend(std::iter::repeat_n(0xaa, len));
            v
        };
        let frame: Vec<u8> = [nal(32, 3), nal(33, 4), nal(34, 2), nal(19, 10)].concat();
        assert_eq!(without_params(&frame), nal(19, 10));
    }

    #[test]
    fn segments_follow_key_frames() {
        let mut m = Muxer::new(3);
        feed(&mut m, 9.0, 20, 2);
        let done: Vec<_> = m.segments.iter().filter(|s| s.done).collect();
        assert_eq!(done.len(), 4, "key frames at 0, 2, 4, 6 and 8 s");
        for s in &done {
            assert!((s.duration() - 2.0).abs() < 0.01, "a segment is one 2 s GOP: {}", s.duration());
            assert!(s.independent());
            assert!(s.parts.iter().all(|p| p.duration <= PART_TARGET + 1e-9));
            assert_eq!(s.parts.len(), 4);
        }
        let pl = m.playlist();
        assert!(pl.contains("#EXT-X-TARGETDURATION:3"));
        assert!(pl.contains("#EXTINF:2.00000,\ns0.m4s"));
        assert!(pl.contains("#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"p4."));
        assert!(m.has_media());
        assert!(m.reached(3, None));
        assert!(m.reached(4, Some(0)));
        assert!(!m.reached(4, None));
        assert!(m.segment(0).is_some());
        assert!(m.segment(4).is_none(), "the open segment is not served whole");
    }

    #[test]
    fn long_gop_is_cut_at_the_target() {
        let mut m = Muxer::new(4);
        feed(&mut m, 21.0, 20, 10);
        let done: Vec<_> = m.segments.iter().filter(|s| s.done).collect();
        assert!(done.iter().all(|s| s.duration() <= 4.0 + 1e-9));
        assert!(done[0].independent() && !done[1].independent() && !done[2].independent());
        assert!(done.iter().any(|s| s.msn > 0 && s.independent()), "the next key frame starts a segment");
    }

    #[test]
    fn first_frames_wait_for_a_key_frame() {
        let mut m = Muxer::new(2);
        m.video(0, b"p", false);
        m.video(4500, b"p", false);
        assert!(m.segments.is_empty() && m.pending_video.is_none());
        m.video(9000, b"k", true);
        m.video(13500, b"p", false);
        assert_eq!(m.segments.len(), 1);
        assert!(m.part_independent && m.video_run.samples.len() == 1, "the part being built starts at the key frame");
    }

    #[test]
    fn aac_config_from_sdp() {
        let t = Track {
            media: "audio".into(),
            codec: Codec::Aac,
            payload_type: 97,
            clock_rate: 16000,
            rtpmap: Some("mpeg4-generic/16000/1".into()),
            fmtp: Some("profile-level-id=1;mode=AAC-hbr;sizelength=13;indexlength=3;indexdeltalength=3;config=1408".into()),
        };
        let a = aac(&t).unwrap();
        assert_eq!((a.rate, a.channels, a.config), (16000, 1, vec![0x14, 0x08]));
    }

    /// The SDP and frame helpers never panic on mangled camera input.
    #[test]
    fn mangled_input_never_panics() {
        let mut m = crate::mangle::Mangler::new(0x415);
        let fmtp = "streamtype=5;profile-level-id=1;mode=AAC-hbr;sizelength=13;config=1408";
        let frame = [&[0u8, 0, 0, 3, 0x40, 1, 2][..], &[0, 0, 0, 3, 0x42, 1, 2], &[0, 0, 0, 4, 0x26, 1, 2, 3]].concat();
        for _ in 0..20_000 {
            let t = Track { media: "audio".into(), codec: Codec::Aac, payload_type: 97, clock_rate: 16_000, rtpmap: Some(m.text("MPEG4-GENERIC/16000/1")), fmtp: Some(m.text(fmtp)) };
            if let Some(a) = aac(&t) {
                let _ = fmp4::init(&fmp4::Video { hevc: None, sps: vec![0x67], pps: vec![0x68], width: 1, height: 1 }, Some(&a));
            }
            let _ = without_params(&m.bytes(&frame));
        }
    }
}
