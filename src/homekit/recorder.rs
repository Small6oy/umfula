//! Recordings for HomeKit Secure Video.
//!
//! Home decides when to record: it watches the motion sensor and, when it
//! wants footage, opens a recording stream on the data stream. It expects
//! the video to start a few seconds *before* that moment, so while recording
//! is switched on we keep the last seconds of the stream in memory (the
//! prebuffer). A recording is sent as fragmented MP4: one initialization
//! segment, then fragments of about four seconds that each start with a key
//! frame, until Home closes the stream.
//!
//! HKSV3 (the client's `hksv3` option): the stream is H.265 (converted on this machine unless the camera
//! sends H.265), each fragment starts with a `prft` box giving its wall-clock start (hubs judge nothing
//! without it), and every fragment is also kept for the camera's own clip upload (`ingest.rs`).
//!
//! Cost: the prebuffer holds the camera's stream open for as long as
//! recording is on in Home and a motion source answers. With recording off
//! nothing is read.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::Notify;
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, info, warn};

use super::camera::Camera;
use super::hds::{Conn, REASON_NORMAL};
use super::opack::Value;
use super::tlv;
use crate::hub::{Codec, Item, Track};
use crate::outputs::fmp4::{self, AUDIO_ID, Run, VIDEO_ID, VIDEO_RATE};

/// Prebuffer cap.
const IDLE_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Backlog cap while sending over a slow link: the oldest groups of pictures are dropped.
const STREAM_MAX_BYTES: usize = 6 * 1024 * 1024;
const MAX_STREAM: Duration = Duration::from_secs(600);
/// A segment goes out in pieces of at most this size.
const CHUNK_MAX: usize = 0x40000;
/// AAC-LC frames are 1024 samples.
const AAC_FRAME: u64 = 1024;
/// The recording audio HomeKit was told about: AAC-LC at 16 kHz.
const AUDIO_RATE: u32 = 16_000;

struct VideoFrame {
    /// µs on the recorder's clock.
    ts: i64,
    key: bool,
    data: Bytes,
}

struct AudioFrame {
    ts: i64,
    data: Bytes,
}

#[derive(Default)]
struct Queue {
    video: VecDeque<VideoFrame>,
    audio: VecDeque<AudioFrame>,
    bytes: usize,
    /// A recording is being sent: the sender takes frames off the front, the reader does not trim.
    streaming: bool,
    /// From the stream description.
    params: Option<(Vec<u8>, Vec<u8>)>,
    /// H.265: VPS, SPS, PPS from the stream description.
    hevc_params: Option<(Vec<u8>, Vec<u8>, Vec<u8>)>,
    hevc: bool,
    audio_config: Option<fmp4::Audio>,
    prebuffer_ms: u32,
}

impl Queue {
    fn drop_front(&mut self) {
        if let Some(f) = self.video.pop_front() {
            self.bytes -= f.data.len();
        }
    }

    /// Drops frames until the queue starts with a key frame (`skip_first`: the one after the first).
    fn drop_to_key(&mut self, skip_first: bool) -> u32 {
        let mut dropped = 0;
        if skip_first && !self.video.is_empty() {
            self.drop_front();
            dropped += 1;
        }
        while self.video.front().is_some_and(|f| !f.key) {
            self.drop_front();
            dropped += 1;
        }
        dropped
    }

    /// Keeps the prebuffer: from the last key frame that is at least `prebuffer_ms` old.
    fn trim(&mut self) {
        let Some(last) = self.video.back().map(|f| f.ts) else { return };
        let keep_from = self.video.iter().rposition(|f| f.key && last - f.ts >= self.prebuffer_ms as i64 * 1000);
        for _ in 0..keep_from.unwrap_or(0) {
            self.drop_front();
        }
        self.drop_to_key(false);
        while self.bytes > IDLE_MAX_BYTES && !self.video.is_empty() {
            self.drop_to_key(true);
        }
        let from = self.video.front().map(|f| f.ts - 200_000).unwrap_or(i64::MAX);
        while self.audio.front().is_some_and(|a| a.ts < from) {
            self.audio.pop_front();
        }
    }

    fn clear(&mut self) {
        self.video.clear();
        self.audio.clear();
        self.bytes = 0;
    }
}

struct Request {
    conn: Arc<Conn>,
    stream_id: i64,
    /// Not yet picked up by the sender.
    fresh: bool,
}

pub struct Recorder {
    camera: Weak<Camera>,
    label: String,
    /// The recorder's clock starts here: (monotonic, wall clock) at the same moment.
    epoch: (Instant, std::time::SystemTime),
    /// HKSV3: where fragments go for the camera's own uploads.
    pub clips: Option<Arc<super::ingest::Clips>>,
    queue: Mutex<Queue>,
    request: Mutex<Option<Request>>,
    /// Something changed: recording switched, a request came or went, the motion source appeared.
    wake: Notify,
    wake_sender: Notify,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

/// What Home selected: prebuffer and fragment length in ms.
pub fn selected_lengths(selected: &[u8]) -> (u32, u32) {
    let read = || -> Option<(u32, u32)> {
        let top = tlv::parse(selected)?;
        let general = tlv::parse(tlv::get(&top, 1)?)?;
        let prebuffer = tlv::get_uint(&general, 1)? as u32;
        let container = tlv::parse(tlv::get(&general, 3)?)?;
        let params = tlv::parse(tlv::get(&container, 2)?)?;
        Some((prebuffer, tlv::get_uint(&params, 1)? as u32))
    };
    let (prebuffer, fragment) = read().unwrap_or((0, 0));
    (if prebuffer == 0 { 4000 } else { prebuffer.min(8000) }, if fragment == 0 { 4000 } else { fragment.clamp(1000, 10_000) })
}

/// The video Home selected for recordings: width, height and bitrate (kbit/s).
pub fn selected_video(selected: &[u8]) -> Option<(u16, u16, u32)> {
    let top = tlv::parse(selected)?;
    let video = tlv::parse(tlv::get(&top, 2)?)?;
    let params = tlv::get(&video, 2).and_then(tlv::parse).unwrap_or_default();
    let attrs = tlv::parse(tlv::get(&video, 3)?)?;
    let (w, h) = (tlv::get_uint(&attrs, 1)? as u16, tlv::get_uint(&attrs, 2)? as u16);
    Some((w, h, tlv::get_uint(&params, 3).unwrap_or(0) as u32))
}

/// AAC audio described by the SDP (mpeg4-generic with a config).
fn aac(t: &Track) -> Option<fmp4::Audio> {
    if t.is_video() || t.codec != Codec::Aac {
        return None;
    }
    let hex = t.fmtp.as_deref()?.split(';').find_map(|p| {
        let (k, v) = p.trim().split_once('=')?;
        k.trim().eq_ignore_ascii_case("config").then(|| v.trim().to_string())
    })?;
    let config: Vec<u8> = (0..hex.len() / 2).filter_map(|i| u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()).collect();
    let channels = t.rtpmap.as_deref().and_then(|r| r.split('/').nth(2)).and_then(|c| c.parse().ok()).unwrap_or(1);
    (config.len() >= 2).then_some(fmp4::Audio { rate: t.clock_rate, channels, config })
}

/// Maps a track's RTP time to µs since `epoch`: the first frame is "now",
/// the rest follow the RTP clock.
struct Clock {
    rate: u32,
    base: Option<i64>,
    last: u32,
    ext: i64,
}

impl Clock {
    fn new(rate: u32) -> Self {
        Self { rate: rate.max(1), base: None, last: 0, ext: 0 }
    }

    fn map(&mut self, rtp: u32, now_us: i64) -> i64 {
        let Some(base) = self.base else {
            self.base = Some(now_us);
            self.last = rtp;
            return now_us;
        };
        self.ext += rtp.wrapping_sub(self.last) as i32 as i64;
        self.last = rtp;
        base + self.ext * 1_000_000 / self.rate as i64
    }
}

impl Recorder {
    pub fn new(camera: Weak<Camera>, label: String, clips: Option<Arc<super::ingest::Clips>>) -> Arc<Self> {
        Arc::new(Self {
            camera,
            label,
            epoch: (Instant::now(), std::time::SystemTime::now()),
            clips,
            queue: Mutex::default(),
            request: Mutex::new(None),
            wake: Notify::new(),
            wake_sender: Notify::new(),
            tasks: Mutex::new(Vec::new()),
        })
    }

    /// Tells the recorder that what it depends on changed. The first call
    /// starts its tasks, so a camera that never records has none.
    pub fn poke(self: &Arc<Self>) {
        let mut tasks = self.tasks.lock().unwrap();
        if tasks.is_empty() {
            tasks.push(tokio::spawn(reader(self.clone())));
            tasks.push(tokio::spawn(sender(self.clone())));
        }
        self.wake.notify_one();
    }

    pub fn busy(&self) -> bool {
        self.request.lock().unwrap().is_some()
    }

    /// Starts sending a recording on `conn`.
    pub fn start(self: &Arc<Self>, conn: Arc<Conn>, stream_id: i64) {
        *self.request.lock().unwrap() = Some(Request { conn, stream_id, fresh: true });
        self.poke();
        self.wake_sender.notify_one();
    }

    /// Ends the recording (on `conn`, or whichever is running). With
    /// `close`, the controller is told why.
    pub fn stop(&self, conn: Option<u64>, close: Option<i64>, why: &str) {
        let taken = {
            let mut r = self.request.lock().unwrap();
            match r.as_ref() {
                Some(req) if conn.is_none_or(|id| id == req.conn.id) => r.take(),
                _ => None,
            }
        };
        let Some(req) = taken else { return };
        info!(client = %self.label, "HomeKit recording {} ended: {why}", req.stream_id);
        if let Some(reason) = close {
            let msg = Value::dict(vec![("streamId", Value::Int(req.stream_id)), ("reason", Value::Int(reason))]);
            tokio::spawn(async move {
                req.conn.event("dataSend", "close", msg).await;
            });
        }
        self.wake.notify_one();
        self.wake_sender.notify_one();
    }

    fn current(&self) -> Option<(Arc<Conn>, i64, bool)> {
        let mut r = self.request.lock().unwrap();
        let req = r.as_mut()?;
        let fresh = std::mem::take(&mut req.fresh);
        Some((req.conn.clone(), req.stream_id, fresh))
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        for t in self.tasks.lock().unwrap().drain(..) {
            t.abort();
        }
    }
}

/// The wall-clock time of a moment on the recorder's clock (µs since its epoch).
fn wall(rec: &Recorder, us: i64) -> std::time::SystemTime {
    rec.epoch.1 + Duration::from_micros(us.max(0) as u64)
}

/// Keeps the prebuffer filled while recording is on.
async fn reader(rec: Arc<Recorder>) {
    let epoch = rec.epoch.0;
    let nowhere = SocketAddr::from(([0, 0, 0, 0], 0));
    loop {
        // Is there a reason to read the stream?
        let plan = {
            let Some(cam) = rec.camera.upgrade() else { return };
            let r = cam.recording();
            let wanted = r.active && cam.homekit_active() && (cam.motion_now().is_some() || rec.busy());
            wanted.then(|| {
                let (stream, want) = cam.recording_target(&r.selected);
                (cam.hub().clone(), stream, want, selected_lengths(&r.selected).0)
            })
        };
        let Some((hub, stream, want, prebuffer_ms)) = plan else {
            {
                let mut q = rec.queue.lock().unwrap();
                if !q.video.is_empty() {
                    debug!(client = %rec.label, "HomeKit recording: prebuffer stopped");
                }
                q.clear();
            }
            rec.wake.notified().await;
            continue;
        };
        let Some(mut sub) = hub.subscribe_want(&stream, &want, nowhere, &format!("{} (recording)", rec.label)).await else {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        };
        let Some(info) = sub.wait_info(Duration::from_secs(12)).await else {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        };
        let Some((vi, vt)) = info.tracks.iter().enumerate().find(|(_, t)| t.is_video()) else {
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        };
        let hevc = rec.clips.is_some();
        if vt.codec != if hevc { Codec::H265 } else { Codec::H264 } {
            warn!(client = %rec.label, "HomeKit recording needs {}; {stream} is not and was not converted", if hevc { "H.265" } else { "H.264" });
            tokio::time::sleep(Duration::from_secs(30)).await;
            continue;
        }
        let audio = info.tracks.iter().enumerate().find_map(|(i, t)| Some((i, aac(t)?)));
        let audio = match audio {
            Some((_, a)) if a.rate != AUDIO_RATE || a.channels != 1 => {
                info!(client = %rec.label, "HomeKit recording: no sound, {stream} has AAC at {} Hz with {} channel(s) and recordings take 16 kHz mono", a.rate, a.channels);
                None
            }
            a => a,
        };
        {
            let mut q = rec.queue.lock().unwrap();
            q.params = vt.fmtp.as_deref().and_then(crate::h264::parameter_sets_from_fmtp);
            q.hevc_params = vt.fmtp.as_deref().and_then(super::h265rtp::params_from_fmtp);
            q.hevc = hevc;
            q.audio_config = audio.as_ref().map(|(_, a)| fmp4::Audio { rate: a.rate, channels: a.channels, config: a.config.clone() });
            q.prebuffer_ms = prebuffer_ms;
        }
        info!(client = %rec.label, "HomeKit recording: keeping the last {prebuffer_ms} ms of {}{}", sub.stream.name, if audio.is_some() { " with sound" } else { "" });
        let mut vclock = Clock::new(VIDEO_RATE);
        let mut aclock = Clock::new(audio.as_ref().map(|(_, a)| a.rate).unwrap_or(AUDIO_RATE));
        let mut backlog: Vec<Arc<Item>> = sub.start_live();
        backlog.reverse();
        loop {
            let item = match backlog.pop() {
                Some(i) => i,
                None => tokio::select! {
                    item = sub.rx.recv() => match item {
                        Ok(i) => i,
                        Err(RecvError::Lagged(n)) => {
                            sub.client.dropped.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                            continue;
                        }
                        Err(RecvError::Closed) => break,
                    },
                    _ = rec.wake.notified() => {
                        // Re-check whether the stream is still wanted.
                        // A new selected configuration (another size or bitrate) starts over on the new stream.
                        let still = rec.camera.upgrade().is_some_and(|cam| {
                            let r = cam.recording();
                            r.active && cam.homekit_active() && (cam.motion_now().is_some() || rec.busy()) && cam.recording_target(&r.selected) == (stream.clone(), want.clone())
                        });
                        if still { continue } else { break }
                    }
                    _ = sub.info.changed() => break,
                },
            };
            let Item::Frame { track, timestamp, key, data } = &*item else { continue };
            let now = epoch.elapsed().as_micros() as i64;
            let mut q = rec.queue.lock().unwrap();
            if *track == vi {
                let ts = vclock.map(*timestamp, now);
                q.bytes += data.len();
                q.video.push_back(VideoFrame { ts, key: *key, data: data.clone() });
                if !q.streaming {
                    q.trim();
                }
                sub.client.frames.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                sub.client.bytes.fetch_add(data.len() as u64, std::sync::atomic::Ordering::Relaxed);
                sub.client.playing.store(true, std::sync::atomic::Ordering::Relaxed);
            } else if audio.as_ref().is_some_and(|(ai, _)| ai == track) {
                let ts = aclock.map(*timestamp, now);
                q.audio.push_back(AudioFrame { ts, data: data.clone() });
            }
        }
        rec.queue.lock().unwrap().clear();
    }
}

/// One recording being sent.
struct Sending {
    conn: Arc<Conn>,
    stream_id: i64,
    /// Number of the next segment (initialization is 1).
    data_seq: i64,
    fragment_seq: u32,
    /// Start of the recording on the recorder's clock.
    t0: Option<i64>,
    with_audio: bool,
    /// Decode time of the next audio frame, in samples.
    audio_next: Option<u64>,
    frames: u32,
    dropped: u32,
    started: Instant,
    /// HKSV3: this recording's number in the clip store.
    clip_recording: Option<u64>,
}

impl Sending {
    /// One segment, in pieces of at most `CHUNK_MAX`.
    async fn packet(&mut self, kind: &str, data: &[u8]) -> bool {
        let chunks: Vec<&[u8]> = data.chunks(CHUNK_MAX).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let last = i + 1 == chunks.len();
            let mut meta = vec![
                ("dataType", Value::Str(kind.into())),
                ("dataSequenceNumber", Value::Int(self.data_seq)),
                ("dataChunkSequenceNumber", Value::Int(i as i64 + 1)),
                ("isLastDataChunk", Value::Bool(last)),
            ];
            if i == 0 {
                meta.push(("dataTotalSize", Value::Int(data.len() as i64)));
            }
            let mut msg = vec![
                ("streamId", Value::Int(self.stream_id)),
                ("packets", Value::Array(vec![Value::dict(vec![("data", Value::Data(chunk.to_vec())), ("metadata", Value::dict(meta))])])),
            ];
            if last {
                msg.push(("endOfStream", Value::Bool(false)));
            }
            if !self.conn.event("dataSend", "data", Value::dict(msg)).await {
                return false;
            }
        }
        self.data_seq += 1;
        true
    }
}

/// What the queue holds for the next step of a recording.
enum Next {
    Wait,
    Init(Vec<u8>, String, Option<super::ingest::Rendition>),
    Fragment(Vec<u8>, usize),
}

fn next(rec: &Recorder, s: &mut Sending, fragment_ms: u32) -> Next {
    let mut q = rec.queue.lock().unwrap();
    while q.bytes > STREAM_MAX_BYTES && !q.video.is_empty() {
        s.dropped += q.drop_to_key(true);
    }
    s.dropped += q.drop_to_key(false);
    let Some(head) = q.video.front() else { return Next::Wait };
    if s.data_seq == 1 && q.hevc {
        // H.265: VPS, SPS and PPS from the key frame, or from the stream description.
        let nals = crate::rtp::nal_units(&head.data);
        let find = |ty: u8| nals.iter().find(|n| !n.is_empty() && (n[0] >> 1) & 0x3f == ty).map(|n| n.to_vec());
        let (vps, sps, pps) = match (find(32), find(33), find(34), &q.hevc_params) {
            (Some(v), Some(s), Some(p), _) => (v, s, p),
            (_, _, _, Some((v, s, p))) => (v.clone(), s.clone(), p.clone()),
            _ => return Next::Wait,
        };
        let Some(info) = crate::h264::h265_sps(&sps) else { return Next::Wait };
        let (width, height) = (info.width, info.height);
        let audio = q.audio_config.as_ref().filter(|_| s.with_audio);
        s.with_audio = audio.is_some();
        let codec = super::ingest::hvc1_codec(&info.profile_tier_level);
        let what = format!("{width}x{height}, H.265 {codec}, {}", if audio.is_some() { "AAC-LC 16 kHz" } else { "no sound" });
        let codecs = if audio.is_some() { format!("{codec},mp4a.40.2") } else { codec };
        let init = fmp4::init(&fmp4::Video { hevc: Some((vps, info)), sps, pps, width, height }, audio);
        let (avg, peak) = super::hksv3::bitrates(height as u16);
        let rendition = super::ingest::Rendition { init: Bytes::from(init.clone()), codecs, width, height, peak_bps: peak * 1000, average_bps: avg * 1000 };
        return Next::Init(init, what, Some(rendition));
    }
    if s.data_seq == 1 {
        // The initialization segment needs the parameter sets: in the key frame, or from the stream description.
        let nals = crate::rtp::nal_units(&head.data);
        let find = |ty: u8| nals.iter().find(|n| n[0] & 0x1F == ty).map(|n| n.to_vec());
        let (sps, pps) = match (find(7), find(8), &q.params) {
            (Some(s), Some(p), _) => (s, p),
            (_, _, Some((s, p))) => (s.clone(), p.clone()),
            _ => return Next::Wait,
        };
        let (width, height) = crate::h264::sps_size(&sps).unwrap_or((1920, 1080));
        let audio = q.audio_config.as_ref().filter(|_| s.with_audio);
        s.with_audio = audio.is_some();
        let what = format!("{width}x{height}, H.264 profile {} level {}, {}", sps.get(1).copied().unwrap_or(0), sps.get(3).copied().unwrap_or(0), if audio.is_some() { "AAC-LC 16 kHz" } else { "no sound" });
        return Next::Init(fmp4::init(&fmp4::Video { hevc: None, sps, pps, width, height }, audio), what, None);
    }
    // A fragment runs from the key frame at the front to the first key frame at least `fragment_ms` later.
    let head_ts = head.ts;
    let Some(end) = q.video.iter().enumerate().skip(1).find(|(_, f)| f.key && f.ts - head_ts >= fragment_ms as i64 * 1000).map(|(i, _)| i) else {
        return Next::Wait;
    };
    let t0 = *s.t0.get_or_insert(head_ts);
    let end_ts = q.video[end].ts;
    let mut video = Run::default();
    for i in 0..end {
        let (f, following) = (&q.video[i], &q.video[i + 1]);
        let d = (following.ts - f.ts) * VIDEO_RATE as i64 / 1_000_000;
        let duration = if d > 0 && d < VIDEO_RATE as i64 { d as u32 } else { VIDEO_RATE / 25 };
        video.push(((f.ts - t0).max(0) * VIDEO_RATE as i64 / 1_000_000) as u64, &f.data, duration, f.key);
    }
    let mut audio = Run::default();
    if s.with_audio {
        // Sound from just before the first picture on; later fragments carry on where the last one ended.
        if s.audio_next.is_none() {
            while q.audio.front().is_some_and(|a| a.ts < head_ts - 32_000) {
                q.audio.pop_front();
            }
        }
        while q.audio.front().is_some_and(|a| a.ts < end_ts) {
            let a = q.audio.pop_front().unwrap();
            let at = *s.audio_next.get_or_insert_with(|| ((a.ts - t0).max(0) as u64) * AUDIO_RATE as u64 / 1_000_000);
            audio.push(at, &a.data, AAC_FRAME as u32, true);
            s.audio_next = Some(at + AAC_FRAME);
        }
    }
    let mut data = fmp4::fragment(s.fragment_seq, &[(VIDEO_ID, &video), (AUDIO_ID, &audio)]);
    s.fragment_seq += 1;
    if q.hevc {
        // HKSV3: the wall-clock start of the fragment in front of it, and a copy for the clip upload.
        let ntp = super::hksv3::ntp(wall(rec, head_ts));
        let mut with = fmp4::prft(VIDEO_ID, ntp, video.base);
        with.extend(&data);
        data = with;
        if let (Some(clips), Some(n)) = (&rec.clips, s.clip_recording) {
            let duration_ms = ((end_ts - head_ts) / 1000).max(1) as u32;
            clips.push(super::ingest::Fragment { recording: n, ntp, duration_ms, data: Bytes::from(data.clone()) });
        }
    }
    for _ in 0..end {
        q.drop_front();
    }
    Next::Fragment(data, end)
}

/// Sends recordings as Home asks for them.
async fn sender(rec: Arc<Recorder>) {
    let mut sending: Option<Sending> = None;
    loop {
        let current = rec.current();
        // A new request, or the one being sent is gone.
        match (&current, &sending) {
            (Some((conn, stream_id, true)), _) => {
                let (with_audio, queued) = {
                    let Some(cam) = rec.camera.upgrade() else { return };
                    let mut q = rec.queue.lock().unwrap();
                    q.streaming = true;
                    let queued = match (q.video.front(), q.video.back()) {
                        (Some(a), Some(b)) => (b.ts - a.ts) / 1000,
                        _ => 0,
                    };
                    (cam.recording().audio_active, queued)
                };
                info!(client = %rec.label, "HomeKit recording {stream_id} started, {queued} ms already kept");
                sending = Some(Sending {
                    conn: conn.clone(),
                    stream_id: *stream_id,
                    data_seq: 1,
                    fragment_seq: 1,
                    t0: None,
                    with_audio,
                    audio_next: None,
                    frames: 0,
                    dropped: 0,
                    started: Instant::now(),
                    clip_recording: None,
                });
            }
            (None, Some(_)) => {}
            (Some((conn, ..)), Some(s)) if conn.id == s.conn.id => {}
            _ => {}
        }
        let gone = match (&current, &sending) {
            (None, Some(_)) => true,
            (Some((conn, ..)), Some(s)) => conn.id != s.conn.id,
            _ => false,
        };
        if gone {
            let s = sending.take().unwrap();
            if let (Some(clips), Some(n)) = (&rec.clips, s.clip_recording) {
                clips.end(n);
            }
            info!(
                client = %rec.label,
                "HomeKit recording {}: sent {} fragment(s), {} frames in {} s, {} dropped",
                s.stream_id,
                s.fragment_seq - 1,
                s.frames,
                s.started.elapsed().as_secs(),
                s.dropped
            );
            let mut q = rec.queue.lock().unwrap();
            q.streaming = false;
            q.trim();
            continue;
        }
        let Some(s) = sending.as_mut() else {
            rec.wake_sender.notified().await;
            continue;
        };
        let fragment_ms = rec.camera.upgrade().map(|cam| selected_lengths(&cam.recording().selected).1).unwrap_or(4000);
        let ok = match next(&rec, s, fragment_ms) {
            Next::Wait => {
                // The next key frame is not there yet.
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                    _ = rec.wake_sender.notified() => {}
                }
                !s.conn.is_closed()
            }
            Next::Init(data, what, rendition) => {
                if let (Some(clips), Some(r)) = (&rec.clips, rendition) {
                    s.clip_recording = Some(clips.begin(r));
                }
                let ok = s.packet("mediaInitialization", &data).await;
                info!(client = %rec.label, "HomeKit recording {}: initialization segment, {} bytes ({what}){}", s.stream_id, data.len(), if ok { "" } else { ", not sent" });
                ok
            }
            Next::Fragment(data, frames) => {
                s.frames += frames as u32;
                debug!(client = %rec.label, "HomeKit recording {}: fragment {}, {frames} frames, {} bytes", s.stream_id, s.fragment_seq - 1, data.len());
                s.packet("mediaFragment", &data).await
            }
        };
        if !ok {
            rec.stop(Some(s.conn.id), None, "sending failed");
        } else if s.started.elapsed() > MAX_STREAM {
            rec.stop(Some(s.conn.id), Some(REASON_NORMAL), "it reached the longest recording length");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ts_ms: i64, key: bool, size: usize) -> VideoFrame {
        VideoFrame { ts: ts_ms * 1000, key, data: Bytes::from(vec![0u8; size]) }
    }

    fn fill(q: &mut Queue, from_ms: i64, to_ms: i64, gop_ms: i64) {
        let mut t = from_ms;
        while t < to_ms {
            q.bytes += 100;
            q.video.push_back(frame(t, t % gop_ms == 0, 100));
            t += 40;
        }
    }

    #[test]
    fn the_prebuffer_starts_at_a_key_frame_old_enough() {
        let mut q = Queue { prebuffer_ms: 4000, ..Default::default() };
        fill(&mut q, 0, 10_000, 2000);
        q.trim();
        let first = q.video.front().unwrap();
        assert!(first.key);
        // Newest frame is at 9960 ms: the last key frame at least 4 s older is the one at 4000.
        assert_eq!(first.ts, 4_000_000);
        assert_eq!(q.bytes, q.video.len() * 100);
        // Too little kept yet: everything stays.
        let mut q = Queue { prebuffer_ms: 4000, ..Default::default() };
        fill(&mut q, 0, 3000, 2000);
        q.trim();
        assert_eq!(q.video.front().unwrap().ts, 0);
    }

    #[test]
    fn the_prebuffer_has_a_size_limit() {
        let mut q = Queue { prebuffer_ms: 4000, ..Default::default() };
        for t in 0..40 {
            q.bytes += 300_000;
            q.video.push_back(frame(t * 100, t % 10 == 0, 300_000));
        }
        q.trim();
        assert!(q.bytes <= IDLE_MAX_BYTES);
        assert!(q.video.front().unwrap().key);
    }

    #[test]
    fn selected_video_is_read() {
        // As HAP-NodeJS writes it: video config = codec, parameters (profile, level, bitrate, I-frame interval), attributes.
        let mut params = tlv::Writer::new();
        params.u8(1, 1).u8(2, 2).u32(3, 2000).u32(4, 4000);
        let mut attrs = tlv::Writer::new();
        attrs.u16(1, 1920).u16(2, 1080).u8(3, 30);
        let mut video = tlv::Writer::new();
        video.u8(1, 0).put(2, &params.0).put(3, &attrs.0);
        let mut top = tlv::Writer::new();
        top.put(2, &video.0);
        assert_eq!(selected_video(&top.0), Some((1920, 1080, 2000)));
        assert_eq!(selected_video(&[]), None);
    }

    #[test]
    fn selected_configuration_gives_the_lengths() {
        // General: prebuffer 4000 ms, trigger motion, container fMP4 with fragments of 4000 ms.
        let general = [0x01, 0x04, 0xA0, 0x0F, 0, 0, 0x02, 0x08, 1, 0, 0, 0, 0, 0, 0, 0, 0x03, 0x0B, 0x01, 0x01, 0x00, 0x02, 0x06, 0x01, 0x04, 0xA0, 0x0F, 0, 0];
        let mut w = tlv::Writer::new();
        w.put(1, &general);
        assert_eq!(selected_lengths(&w.0), (4000, 4000));
        assert_eq!(selected_lengths(&[]), (4000, 4000), "nothing selected: the usual lengths");
    }

    #[test]
    fn clock_follows_rtp_time() {
        let mut c = Clock::new(90_000);
        assert_eq!(c.map(u32::MAX - 899, 5_000_000), 5_000_000);
        assert_eq!(c.map(u32::MAX.wrapping_add(8101), 9_999_999), 5_100_000, "wraps, and ignores arrival time");
    }
}
