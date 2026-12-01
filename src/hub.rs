//! The stream hub: one source task per configured stream pulls from the camera
//! and fans frames out to any number of clients.
//!
//! Every client reads from a bounded queue. A client that falls behind loses
//! frames (and resumes at the next key frame); it can never slow down the
//! source or the other clients.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use bytes::Bytes;
use futures::StreamExt;
use retina::client::{
    Credentials, InitialTimestampPolicy, PlayOptions, Session, SessionIdPolicy, SessionOptions,
    SetupOptions, Transport,
};
use retina::codec::{CodecItem, FrameFormat, ParameterSetInsertion};
use tokio::sync::{Notify, broadcast, watch};
use tracing::{debug, info, warn};

use crate::config::{Config, StreamConfig};
use crate::sdp;

/// How umfula re-packetises a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    H265,
    Aac,
    /// Audio whose RTP payload is the frame itself (G.711, G.726, Opus, L16).
    Passthrough,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub media: String,
    pub codec: Codec,
    pub payload_type: u8,
    pub clock_rate: u32,
    pub rtpmap: Option<String>,
    pub fmtp: Option<String>,
}

impl Track {
    pub fn is_video(&self) -> bool {
        self.media == "video"
    }

    /// Short label for logs and the status page, e.g. `H265/90000`.
    pub fn label(&self) -> String {
        self.rtpmap
            .clone()
            .unwrap_or_else(|| format!("pt{}/{}", self.payload_type, self.clock_rate))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamInfo {
    pub tracks: Vec<Track>,
}

/// What travels through a stream's queue.
#[derive(Debug)]
pub enum Item {
    Frame {
        track: usize,
        /// RTP timestamp, continuous across source reconnects.
        timestamp: u32,
        key: bool,
        data: Bytes,
    },
    /// The source's wall-clock mapping for a track (from its RTCP sender report).
    SenderReport {
        track: usize,
        ntp: u64,
        timestamp: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceState {
    Idle,
    Connecting,
    Live,
    Retrying,
}

impl SourceState {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceState::Idle => "idle",
            SourceState::Connecting => "connecting",
            SourceState::Live => "live",
            SourceState::Retrying => "retrying",
        }
    }
}

#[derive(Debug)]
struct Status {
    state: SourceState,
    last_error: Option<String>,
    live_since: Option<Instant>,
}

pub struct StreamState {
    pub name: String,
    pub cfg: StreamConfig,
    /// Source address without credentials, safe to show.
    pub source_display: String,
    tx: broadcast::Sender<Arc<Item>>,
    info: watch::Sender<Option<Arc<StreamInfo>>>,
    subscribers: AtomicUsize,
    wake: Notify,
    status: Mutex<Status>,
    pub frames: AtomicU64,
    pub bytes: AtomicU64,
    pub connects: AtomicU64,
    pub dropped: AtomicU64,
}

/// A point-in-time view of one stream for the status API.
pub struct Snapshot {
    pub state: SourceState,
    pub last_error: Option<String>,
    pub live_secs: Option<u64>,
    pub clients: usize,
    pub tracks: Vec<String>,
}

impl StreamState {
    pub fn clients(&self) -> usize {
        self.subscribers.load(Ordering::Relaxed)
    }

    pub fn snapshot(&self) -> Snapshot {
        let st = self.status.lock().unwrap();
        Snapshot {
            state: st.state,
            last_error: st.last_error.clone(),
            live_secs: st.live_since.map(|t| t.elapsed().as_secs()),
            clients: self.clients(),
            tracks: self
                .info
                .borrow()
                .as_ref()
                .map(|i| i.tracks.iter().map(Track::label).collect())
                .unwrap_or_default(),
        }
    }

    fn set_state(&self, state: SourceState) {
        let mut st = self.status.lock().unwrap();
        st.state = state;
        match state {
            SourceState::Live => {
                st.live_since = Some(Instant::now());
                st.last_error = None;
            }
            _ => st.live_since = None,
        }
    }

    fn set_error(&self, err: String) {
        let mut st = self.status.lock().unwrap();
        st.state = SourceState::Retrying;
        st.live_since = None;
        st.last_error = Some(err);
    }
}

/// A client's place in a stream. While one exists, an on-demand source stays
/// connected.
pub struct Subscription {
    pub stream: Arc<StreamState>,
    pub rx: broadcast::Receiver<Arc<Item>>,
    pub info: watch::Receiver<Option<Arc<StreamInfo>>>,
}

impl Subscription {
    /// Waits until the source has described its tracks.
    pub async fn wait_info(&mut self, limit: Duration) -> Option<Arc<StreamInfo>> {
        let ready = self.info.wait_for(|i| i.is_some());
        match tokio::time::timeout(limit, ready).await {
            Ok(Ok(i)) => i.clone(),
            _ => None,
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.stream.subscribers.fetch_sub(1, Ordering::Relaxed);
    }
}

pub struct Hub {
    streams: BTreeMap<String, Arc<StreamState>>,
}

impl Hub {
    /// Creates the hub and starts one source task per stream.
    pub fn start(cfg: &Config) -> Arc<Self> {
        let mut streams = BTreeMap::new();
        for (name, sc) in &cfg.streams {
            let (tx, _) = broadcast::channel(sc.queue_frames);
            let (info, _) = watch::channel(None);
            let st = Arc::new(StreamState {
                name: name.clone(),
                cfg: sc.clone(),
                source_display: display_url(&sc.source),
                tx,
                info,
                subscribers: AtomicUsize::new(0),
                wake: Notify::new(),
                status: Mutex::new(Status {
                    state: SourceState::Idle,
                    last_error: None,
                    live_since: None,
                }),
                frames: AtomicU64::new(0),
                bytes: AtomicU64::new(0),
                connects: AtomicU64::new(0),
                dropped: AtomicU64::new(0),
            });
            tokio::spawn(run_source(st.clone()));
            streams.insert(name.clone(), st);
        }
        Arc::new(Self { streams })
    }

    pub fn streams(&self) -> impl Iterator<Item = &Arc<StreamState>> {
        self.streams.values()
    }

    pub fn subscribe(&self, name: &str) -> Option<Subscription> {
        let st = self.streams.get(name)?.clone();
        st.subscribers.fetch_add(1, Ordering::Relaxed);
        st.wake.notify_one();
        Some(Subscription {
            rx: st.tx.subscribe(),
            info: st.info.subscribe(),
            stream: st,
        })
    }
}

/// `rtsp://user:pw@host/path?token=x` -> `rtsp://host/path`.
fn display_url(source: &str) -> String {
    match url::Url::parse(source) {
        Ok(mut u) => {
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.set_query(None);
            u.to_string()
        }
        Err(_) => "(invalid)".into(),
    }
}

/// Keeps a track's outgoing timestamps continuous when the source reconnects
/// (a new camera session starts from a new random RTP timestamp).
#[derive(Default)]
struct TrackClock {
    offset: u32,
    last: Option<(u32, Instant)>,
    fresh: bool,
}

impl TrackClock {
    fn map(&mut self, source_ts: u32, clock_rate: u32) -> u32 {
        if self.fresh {
            self.fresh = false;
            self.offset = match self.last {
                Some((ts, at)) => {
                    let gap = (at.elapsed().as_secs_f64() * f64::from(clock_rate)) as u32;
                    ts.wrapping_add(gap.max(1)).wrapping_sub(source_ts)
                }
                None => 0,
            };
        }
        let out = source_ts.wrapping_add(self.offset);
        self.last = Some((out, Instant::now()));
        out
    }
}

async fn run_source(st: Arc<StreamState>) {
    let mut clocks: Vec<TrackClock> = Vec::new();
    let mut backoff = Duration::from_secs(1);
    let mut failing = false;
    loop {
        if st.cfg.on_demand {
            loop {
                let woken = st.wake.notified();
                if st.clients() > 0 {
                    break;
                }
                st.set_state(SourceState::Idle);
                woken.await;
            }
        }
        st.set_state(SourceState::Connecting);
        let started = Instant::now();
        let connects_before = st.connects.load(Ordering::Relaxed);
        match run_session(&st, &mut clocks).await {
            Ok(()) => {
                info!(stream = %st.name, "source closed: no clients");
                failing = false;
                backoff = Duration::from_secs(1);
                continue;
            }
            Err(e) => {
                // retina appends connection details on further lines.
                let msg = format!("{e:#}").lines().next().unwrap_or("").to_string();
                let was_live = st.connects.load(Ordering::Relaxed) > connects_before;
                // Warn once when a working source is lost or the first attempt
                // fails, not on every retry after that.
                if failing && !was_live {
                    debug!(stream = %st.name, "source still failing: {msg}");
                } else {
                    warn!(stream = %st.name, "source lost: {msg}");
                }
                failing = true;
                st.set_error(msg);
            }
        }
        if started.elapsed() >= Duration::from_secs(30) {
            backoff = Duration::from_secs(1);
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

fn classify(media: &str, encoding: &str) -> Option<Codec> {
    match (media, encoding) {
        ("video", "h264") => Some(Codec::H264),
        ("video", "h265") => Some(Codec::H265),
        ("audio", "mpeg4-generic") => Some(Codec::Aac),
        (
            "audio",
            "pcma" | "pcmu" | "g722" | "g726-16" | "g726-24" | "g726-32" | "g726-40" | "l16"
            | "opus",
        ) => Some(Codec::Passthrough),
        _ => None,
    }
}

/// One connection to the source. Returns `Ok` when it was closed because no
/// client is watching, `Err` when the source failed.
async fn run_session(st: &Arc<StreamState>, clocks: &mut Vec<TrackClock>) -> anyhow::Result<()> {
    let mut url = url::Url::parse(&st.cfg.source)?;
    let creds = (!url.username().is_empty()).then(|| Credentials {
        username: percent_decode(url.username()),
        password: percent_decode(url.password().unwrap_or("")),
    });
    let _ = url.set_username("");
    let _ = url.set_password(None);

    let options = SessionOptions::default()
        .creds(creds)
        // go2rtc answers each SETUP with a new session id.
        .session_id(SessionIdPolicy::UseFirst)
        .user_agent(format!("umfula/{}", env!("CARGO_PKG_VERSION")));
    let connect = Duration::from_secs(st.cfg.stall_secs.max(5));
    let mut session = tokio::time::timeout(connect, Session::describe(url, options))
        .await
        .map_err(|_| anyhow!("timed out connecting"))?
        .context("DESCRIBE failed")?;

    let descs = sdp::parse_media(std::str::from_utf8(session.sdp()).unwrap_or(""));
    let mut tracks: Vec<Track> = Vec::new();
    let mut track_of_stream: Vec<Option<usize>> = Vec::new();
    for (i, s) in session.streams().iter().enumerate() {
        let Some(codec) = classify(s.media(), s.encoding_name()) else {
            debug!(stream = %st.name, "skipping {} {}", s.media(), s.encoding_name());
            track_of_stream.push(None);
            continue;
        };
        let pt = s.rtp_payload_type();
        let desc = descs
            .get(i)
            .filter(|d| d.payload_type == pt)
            .or_else(|| descs.iter().find(|d| d.payload_type == pt && d.media == s.media()));
        let fmtp = sdp::out_fmtp(codec, desc.and_then(|d| d.fmtp.as_deref()));
        if codec == Codec::Aac && fmtp.is_none() {
            debug!(stream = %st.name, "skipping AAC track without a config");
            track_of_stream.push(None);
            continue;
        }
        track_of_stream.push(Some(tracks.len()));
        tracks.push(Track {
            media: s.media().to_string(),
            codec,
            payload_type: pt,
            clock_rate: s.clock_rate_hz(),
            rtpmap: desc.and_then(|d| d.rtpmap.clone()),
            fmtp,
        });
    }
    if tracks.is_empty() {
        bail!("source offers no track umfula can relay");
    }

    let transport = match st.cfg.transport.as_str() {
        "udp" => Transport::Udp(Default::default()),
        _ => Transport::Tcp(Default::default()),
    };
    let format = FrameFormat {
        parameter_set_insertion: ParameterSetInsertion::EachKeyFrame,
        ..FrameFormat::MP4
    };
    for (i, t) in track_of_stream.iter().enumerate() {
        if t.is_some() {
            session
                .setup(
                    i,
                    SetupOptions::default()
                        .transport(transport.clone())
                        .frame_format(format),
                )
                .await
                .with_context(|| format!("SETUP of track {i} failed"))?;
        }
    }
    let play = PlayOptions::default().initial_timestamp(InitialTimestampPolicy::Permissive);
    let mut demuxed = session
        .play(play)
        .await
        .context("PLAY failed")?
        .demuxed()
        .context("demux failed")?;

    // Clients keep their connection across a source reconnect as long as the
    // tracks are the same. A changed layout is published, which ends them.
    let info = Arc::new(StreamInfo { tracks });
    let same = st.info.borrow().as_ref().is_some_and(|old| **old == *info);
    if !same {
        clocks.clear();
        st.info.send_replace(Some(info.clone()));
    }
    clocks.resize_with(info.tracks.len(), TrackClock::default);
    for c in clocks.iter_mut() {
        c.fresh = true;
    }
    st.connects.fetch_add(1, Ordering::Relaxed);
    st.set_state(SourceState::Live);
    info!(
        stream = %st.name,
        tracks = %info.tracks.iter().map(Track::label).collect::<Vec<_>>().join(", "),
        "source live"
    );

    let stall = Duration::from_secs(st.cfg.stall_secs.max(1));
    let idle = Duration::from_secs(st.cfg.idle_secs);
    let mut last_item = Instant::now();
    let mut unwatched_since: Option<Instant> = None;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            item = demuxed.next() => {
                let item = item.ok_or_else(|| anyhow!("source closed the connection"))??;
                last_item = Instant::now();
                let out = match item {
                    CodecItem::VideoFrame(f) => {
                        let Some(track) = track_of_stream.get(f.stream_id()).copied().flatten() else { continue };
                        let ts = clocks[track].map(f.timestamp().timestamp() as u32, info.tracks[track].clock_rate);
                        let key = f.is_random_access_point();
                        Item::Frame { track, timestamp: ts, key, data: Bytes::from(f.into_data()) }
                    }
                    CodecItem::AudioFrame(f) => {
                        let Some(track) = track_of_stream.get(f.stream_id()).copied().flatten() else { continue };
                        let ts = clocks[track].map(f.timestamp().timestamp() as u32, info.tracks[track].clock_rate);
                        Item::Frame { track, timestamp: ts, key: false, data: Bytes::copy_from_slice(f.data()) }
                    }
                    CodecItem::Rtcp(r) => {
                        let Some(track) = track_of_stream.get(r.stream_id()).copied().flatten() else { continue };
                        // Before the first frame of this session the offset isn't known yet.
                        if clocks[track].fresh { continue }
                        let Some(sr) = r.pkts().find_map(|p| p.as_sender_report().ok().flatten()) else { continue };
                        Item::SenderReport {
                            track,
                            ntp: sr.ntp_timestamp().0,
                            timestamp: sr.rtp_timestamp().wrapping_add(clocks[track].offset),
                        }
                    }
                    _ => continue,
                };
                if let Item::Frame { data, .. } = &out {
                    st.frames.fetch_add(1, Ordering::Relaxed);
                    st.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                }
                // An error only means nobody is listening right now.
                let _ = st.tx.send(Arc::new(out));
            }
            _ = tick.tick() => {
                if last_item.elapsed() >= stall {
                    bail!("no data for {} s", stall.as_secs());
                }
                if st.cfg.on_demand && st.clients() == 0 {
                    let since = *unwatched_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= idle {
                        return Ok(());
                    }
                } else {
                    unwatched_since = None;
                }
            }
        }
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_url_hides_credentials() {
        assert_eq!(
            display_url("rtsp://admin:s3cret@192.0.2.9:554/ch0?token=abc"),
            "rtsp://192.0.2.9:554/ch0"
        );
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("p%40ss%3Aw"), "p@ss:w");
        assert_eq!(percent_decode("plain"), "plain");
        assert_eq!(percent_decode("bad%4"), "bad%4");
        assert_eq!(percent_decode("end%40"), "end@");
    }

    #[test]
    fn clock_stays_continuous_over_a_reconnect() {
        let mut c = TrackClock { fresh: true, ..Default::default() };
        assert_eq!(c.map(1000, 90000), 1000);
        assert_eq!(c.map(4000, 90000), 4000);
        // New source session starts from an unrelated timestamp.
        c.fresh = true;
        let first = c.map(4_000_000_000, 90000);
        assert!(first > 4000 && first < 4000 + 90000, "{first}");
        assert_eq!(c.map(4_000_003_000, 90000), first + 3000);
    }

    #[test]
    fn classify_known_codecs() {
        assert_eq!(classify("video", "h265"), Some(Codec::H265));
        assert_eq!(classify("audio", "mpeg4-generic"), Some(Codec::Aac));
        assert_eq!(classify("audio", "opus"), Some(Codec::Passthrough));
        assert_eq!(classify("application", "vnd.onvif.metadata"), None);
        assert_eq!(classify("video", "jpeg"), None);
    }
}
