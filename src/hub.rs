//! The stream hub: one source task per configured stream pulls from the camera
//! and fans frames out to any number of clients.
//!
//! Every client reads from a bounded queue. A client that falls behind loses
//! frames (and resumes at the next key frame); it can never slow down the
//! source or the other clients.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use bytes::Bytes;
use futures::StreamExt;
use retina::client::{
    Credentials, Described, InitialTimestampPolicy, PlayOptions, Session, SessionIdPolicy,
    SessionOptions, SetupOptions, Transport,
};
use retina::codec::{CodecItem, FrameFormat, ParameterSetInsertion};
use tokio::sync::{Notify, broadcast, watch};
use tracing::{debug, info, warn};

use crate::config::{Config, StreamConfig};
use crate::convert::{self, Want};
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

/// Asking the camera for key frames (see [`StreamState::want_key_frame`]).
#[derive(Default)]
struct KeyAsk {
    last: Option<Instant>,
    /// Asks in a row that brought no key frame.
    misses: u32,
    off: bool,
}

/// At most one ask per stream this often.
const KEY_ASK_EVERY: Duration = Duration::from_secs(10);
/// A key frame within this long after asking counts as the answer.
const KEY_ASK_WAIT: Duration = Duration::from_secs(2);
/// After this many asks without a key frame, the camera is not asked again.
const KEY_ASK_MISSES: u32 = 3;

#[derive(Debug, PartialEq, Eq)]
enum KeyAnswer {
    Answered,
    /// A key frame came, but the camera's own was due by then anyway.
    Inconclusive,
    Missed,
}

/// What an ask for a key frame showed: `got` = how long after `asked` the
/// next key frame came (if it did), `due` = when the camera's own was due.
fn judge_key_ask(sent: bool, got: Option<Duration>, asked: Instant, due: Option<Instant>) -> KeyAnswer {
    match got {
        Some(after) if sent && due.is_some_and(|d| d <= asked + after + Duration::from_millis(150)) => KeyAnswer::Inconclusive,
        Some(after) if sent && after <= KEY_ASK_WAIT => KeyAnswer::Answered,
        _ => KeyAnswer::Missed,
    }
}

#[derive(Debug)]
struct Status {
    state: SourceState,
    last_error: Option<String>,
    live_since: Option<Instant>,
}

/// Everything a stream carried since its last video key frame, in order: what
/// a new client needs to show a picture at once.
#[derive(Default)]
struct KeyCache {
    items: Vec<Arc<Item>>,
    bytes: usize,
    /// False until a key frame arrives, and after the cache overflowed.
    valid: bool,
    /// When the cached key frame arrived, for the age limit on new clients.
    key_at: Option<Instant>,
    /// RTP time of the last video key frame, and the gap before it (90 kHz).
    last_key: Option<u32>,
    /// When the last video key frame arrived (kept with the cache off too).
    last_key_at: Option<Instant>,
    key_interval: Option<u32>,
}

/// A camera with a very long key-frame interval is not worth this much
/// memory; past these the cache waits for the next key frame.
const KEY_CACHE_MAX_ITEMS: usize = 2048;
const KEY_CACHE_MAX_BYTES: usize = 8 << 20;

impl KeyCache {
    fn push(&mut self, item: &Arc<Item>, video: bool) {
        let size = match &**item {
            Item::Frame { key, data, .. } => {
                if video && *key {
                    self.clear();
                    self.valid = true;
                    self.key_at = Some(Instant::now());
                }
                data.len()
            }
            Item::SenderReport { .. } => 0,
        };
        if !self.valid {
            return;
        }
        if self.items.len() >= KEY_CACHE_MAX_ITEMS || self.bytes + size > KEY_CACHE_MAX_BYTES {
            self.clear();
            return;
        }
        self.bytes += size;
        self.items.push(item.clone());
    }

    /// Notes a video key frame's time, for the key-frame interval.
    fn note_key(&mut self, timestamp: u32) {
        if let Some(last) = self.last_key {
            let gap = timestamp.wrapping_sub(last);
            // Over a minute (or a step back) is a source restart, not an interval.
            if gap > 0 && gap <= 60 * 90_000 {
                self.key_interval = Some(gap);
            }
        }
        self.last_key = Some(timestamp);
        self.last_key_at = Some(Instant::now());
    }

    /// When the camera's own next key frame is due, once its interval is known.
    fn next_key_due(&self) -> Option<Instant> {
        let ticks = self.key_interval?;
        Some(self.last_key_at? + Duration::from_micros(ticks as u64 * 1_000_000 / 90_000))
    }

    fn clear(&mut self) {
        self.items = Vec::new();
        self.bytes = 0;
        self.valid = false;
        self.key_at = None;
    }

    /// The cached frames for a new client, or none when the key frame is
    /// older than `max_age` (the client then waits for the next one).
    fn burst(&self, max_age: Option<Duration>) -> Vec<Arc<Item>> {
        match (max_age, self.key_at) {
            (Some(max), Some(at)) if at.elapsed() > max => Vec::new(),
            _ => self.items.clone(),
        }
    }
}

/// Counters for one connected client, shown on the status page.
pub struct ClientStats {
    pub id: u64,
    pub peer: SocketAddr,
    pub user_agent: String,
    /// The added client this connection said it is (`?client=<id>` in its
    /// play URL), so the page knows whose connection it is without being
    /// told the client's address.
    pub tag: std::sync::OnceLock<String>,
    pub connected: Instant,
    pub playing: AtomicBool,
    /// Bytes written to the client's socket (RTP and RTCP, with framing).
    pub bytes: AtomicU64,
    pub frames: AtomicU64,
    /// Queue items this client lost by being too slow.
    pub dropped: AtomicU64,
    /// Key frames the client asked for (WebRTC PLI/FIR).
    pub key_requests: AtomicU64,
    /// Asks the connection to end, so the client reconnects with new settings.
    pub kick: Notify,
    /// The video bitrate this client asks for, in kbit/s (0 = none). An
    /// adaptive conversion (`abr`) encodes at the lowest ask of its clients
    /// and follows changes while it runs (HomeKit Reconfigure, Matter).
    pub want_kbps: AtomicU32,
}

pub struct StreamState {
    pub name: String,
    pub cfg: StreamConfig,
    /// Added from the status page (saved in the data folder), not the config file.
    pub adopted: bool,
    /// Source address without credentials, safe to show.
    pub source_display: String,
    /// The source's host name or address, to match it to a discovered camera.
    pub source_host: String,
    tx: broadcast::Sender<Arc<Item>>,
    key_cache: Mutex<KeyCache>,
    info: watch::Sender<Option<Arc<StreamInfo>>>,
    subscribers: AtomicUsize,
    wake: Notify,
    status: Mutex<Status>,
    pub frames: AtomicU64,
    pub video_frames: AtomicU64,
    pub bytes: AtomicU64,
    pub connects: AtomicU64,
    pub dropped: AtomicU64,
    /// Video key frames from the source.
    pub key_frames: AtomicU64,
    /// Times the camera was asked for a key frame.
    pub key_asks: AtomicU64,
    key_ask: Mutex<KeyAsk>,
    clients: Mutex<BTreeMap<u64, Arc<ClientStats>>>,
    /// Set for a derived stream: `<base>@<spec>`, the base stream converted
    /// (where needed) into what `want` accepts.
    pub derive: Option<Derive>,
    /// What the conversion does per track, for the page (derived streams).
    pub plan: Mutex<Option<serde_json::Value>>,
    /// Video bitrate lately (kbit/s, 0 = not known yet) and picture height
    /// from the last key frame's SPS (0 = not known).
    pub video_kbps: AtomicU32,
    pub height: AtomicU32,
    /// Picture width from the same SPS (0 = not known).
    pub width: AtomicU32,
    hub: Weak<Hub>,
}

#[derive(Debug, Clone)]
pub struct Derive {
    pub base: String,
    pub want: Want,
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
    /// The track description, if the source has been seen.
    pub fn info_now(&self) -> Option<Arc<StreamInfo>> {
        self.info.borrow().clone()
    }

    /// Publishes a new track description (a change ends current clients).
    pub(crate) fn set_info(&self, info: Arc<StreamInfo>) -> bool {
        let same = self.info.borrow().as_ref().is_some_and(|old| **old == *info);
        if !same {
            self.info.send_replace(Some(info));
        }
        !same
    }

    pub(crate) fn clear_key_cache(&self) {
        self.key_cache.lock().unwrap().clear();
    }

    /// What the conversion plan needs to know about this (base) stream.
    pub fn measured(&self) -> convert::Measured {
        let k = self.video_kbps.load(Ordering::Relaxed);
        let h = self.height.load(Ordering::Relaxed);
        convert::Measured { height: (h > 0).then_some(h), video_kbps: (k > 0).then_some(k) }
    }

    /// Picture size from the last key frame's SPS, when known.
    pub fn size(&self) -> Option<(u32, u32)> {
        let (w, h) = (self.width.load(Ordering::Relaxed), self.height.load(Ordering::Relaxed));
        (w > 0 && h > 0).then_some((w, h))
    }

    /// The lowest video bitrate the clients ask for (kbit/s), if any asks.
    pub fn requested_kbps(&self) -> Option<u32> {
        self.clients.lock().unwrap().values().map(|c| c.want_kbps.load(Ordering::Relaxed)).filter(|k| *k > 0).min()
    }

    pub fn hub(&self) -> Option<Arc<Hub>> {
        self.hub.upgrade()
    }

    /// A client has to wait for the next key frame: ask the camera for one
    /// (go2rtc 1.10.0 does the same for new consumers, #2724). Only for a
    /// source that has been live a while (a new connection gets a key frame
    /// anyway), at most every [`KEY_ASK_EVERY`], and never again after
    /// [`KEY_ASK_MISSES`] asks in a row that brought none. Derived streams
    /// make their own key frames.
    pub fn want_key_frame(self: &Arc<Self>) {
        if self.derive.is_some() || !self.cfg.request_key_frames {
            return;
        }
        let settled = {
            let st = self.status.lock().unwrap();
            st.state == SourceState::Live && st.live_since.is_some_and(|t| t.elapsed() >= Duration::from_secs(3))
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        {
            let mut ask = self.key_ask.lock().unwrap();
            if !settled || ask.off || ask.last.is_some_and(|t| t.elapsed() < KEY_ASK_EVERY) {
                return;
            }
            ask.last = Some(Instant::now());
        }
        let st = self.clone();
        let due = self.key_cache.lock().unwrap().next_key_due();
        rt.spawn(async move {
            let before = st.key_frames.load(Ordering::Relaxed);
            st.key_asks.fetch_add(1, Ordering::Relaxed);
            let asked = Instant::now();
            let sent = crate::rtspc::play_once(&st.cfg.source).await;
            let mut got = None;
            while asked.elapsed() < KEY_ASK_WAIT + Duration::from_secs(1) {
                if st.key_frames.load(Ordering::Relaxed) > before {
                    got = Some(asked.elapsed());
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let mut ask = st.key_ask.lock().unwrap();
            match judge_key_ask(sent.is_ok(), got, asked, due) {
                KeyAnswer::Inconclusive => {
                    debug!(stream = %st.name, "asked the camera for a key frame: one came, but its own was due");
                }
                KeyAnswer::Answered => {
                    ask.misses = 0;
                    debug!(stream = %st.name, ms = got.unwrap_or_default().as_millis() as u64, "asked the camera for a key frame: came");
                }
                KeyAnswer::Missed => {
                    ask.misses += 1;
                    let why = sent.as_ref().err().map(|e| format!("{e:#}")).unwrap_or_else(|| "no key frame came".into());
                    if ask.misses >= KEY_ASK_MISSES {
                        ask.off = true;
                        info!(stream = %st.name, "the camera does not send a key frame when asked ({why}); not asking again");
                    } else {
                        debug!(stream = %st.name, "asked the camera for a key frame: {why}");
                    }
                }
            }
        });
    }

    /// The time between the last two video key frames, once seen.
    pub fn key_interval(&self) -> Option<Duration> {
        let ticks = self.key_cache.lock().unwrap().key_interval?;
        Some(Duration::from_micros(ticks as u64 * 1_000_000 / 90_000))
    }

    pub fn clients(&self) -> usize {
        self.subscribers.load(Ordering::Relaxed)
    }

    pub fn client_list(&self) -> Vec<Arc<ClientStats>> {
        self.clients.lock().unwrap().values().cloned().collect()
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

    /// Hands one item to every client. The cache is updated under the same
    /// lock, so `Subscription::start_live` sees each item exactly once.
    pub(crate) fn publish(&self, item: Item, video: bool) {
        let item = Arc::new(item);
        let mut cache = self.key_cache.lock().unwrap();
        if video && let Item::Frame { key: true, timestamp, .. } = &*item {
            cache.note_key(*timestamp);
            self.key_frames.fetch_add(1, Ordering::Relaxed);
        }
        if self.cfg.key_frame_cache {
            cache.push(&item, video);
        }
        // An error only means nobody is listening right now.
        let _ = self.tx.send(item);
    }

    pub(crate) fn set_state(&self, state: SourceState) {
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

    pub(crate) fn set_error(&self, err: String) {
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
    pub client: Arc<ClientStats>,
    pub rx: broadcast::Receiver<Arc<Item>>,
    pub info: watch::Receiver<Option<Arc<StreamInfo>>>,
}

impl Subscription {
    /// Starts playing from now: drops what queued up during setup and
    /// returns the cached frames since the last key frame, to send first.
    /// Nothing is in both the returned list and the queue.
    /// A key frame older than the stream's `key_frame_cache_max_secs` is not
    /// sent: the client starts at the next one instead of that far behind.
    pub fn start_live(&mut self) -> Vec<Arc<Item>> {
        let max_age = self.stream.cfg.key_cache_max_age();
        let burst = {
            let cache = self.stream.key_cache.lock().unwrap();
            self.rx = self.rx.resubscribe();
            cache.burst(max_age)
        };
        if burst.is_empty() {
            self.stream.want_key_frame();
        }
        burst
    }

    /// `start_live` with the whole cache whatever its age, for HLS: it turns
    /// the cache into its first segment, and its players start from the
    /// playlist's live edge anyway.
    pub fn start_live_full(&mut self) -> Vec<Arc<Item>> {
        let burst = {
            let cache = self.stream.key_cache.lock().unwrap();
            self.rx = self.rx.resubscribe();
            cache.burst(None)
        };
        if burst.is_empty() {
            self.stream.want_key_frame();
        }
        burst
    }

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
        self.stream.clients.lock().unwrap().remove(&self.client.id);
        self.stream.subscribers.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Entry {
    state: Arc<StreamState>,
    task: tokio::task::JoinHandle<()>,
}

/// What RTSP clients accept, as set on the page.
#[derive(Default)]
struct Wants {
    /// Added clients, by id.
    by_tag: std::collections::HashMap<String, Want>,
    /// Clients that just connect, by `ip\nuser agent`: all their streams.
    by_peer: std::collections::HashMap<String, Want>,
    /// One stream of such a client, by `ip\nuser agent\nstream`.
    by_peer_stream: std::collections::HashMap<String, Want>,
}

impl Wants {
    /// `peer` is `ip\nuser agent`.
    fn pick(&self, tag: Option<&str>, peer: &str, stream: &str) -> Want {
        if let Some(t) = tag
            && let Some(want) = self.by_tag.get(t)
        {
            return want.clone();
        }
        if let Some(want) = self.by_peer_stream.get(&format!("{peer}\n{stream}")) {
            return want.clone();
        }
        self.by_peer.get(peer).cloned().unwrap_or_default()
    }
}

pub struct Hub {
    streams: RwLock<BTreeMap<String, Entry>>,
    pub started: Instant,
    next_client: AtomicU64,
    me: Weak<Hub>,
    /// What RTSP clients accept, set on the page: by added client id (its
    /// `?client=` tag) and by `ip\nuser agent` for clients that just connect.
    wants: RwLock<Wants>,
}

fn spawn_stream(hub: &Weak<Hub>, name: &str, cfg: &StreamConfig, adopted: bool, derive: Option<Derive>) -> Entry {
    let (tx, _) = broadcast::channel(cfg.queue_frames);
    let (info, _) = watch::channel(None);
    let state = Arc::new(StreamState {
        name: name.to_string(),
        cfg: cfg.clone(),
        adopted,
        source_display: display_url(&cfg.source),
        source_host: url::Url::parse(&cfg.source)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_default(),
        tx,
        key_cache: Mutex::new(KeyCache::default()),
        info,
        subscribers: AtomicUsize::new(0),
        wake: Notify::new(),
        status: Mutex::new(Status {
            state: SourceState::Idle,
            last_error: None,
            live_since: None,
        }),
        frames: AtomicU64::new(0),
        video_frames: AtomicU64::new(0),
        bytes: AtomicU64::new(0),
        connects: AtomicU64::new(0),
        dropped: AtomicU64::new(0),
        key_frames: AtomicU64::new(0),
        key_asks: AtomicU64::new(0),
        key_ask: Mutex::new(KeyAsk::default()),
        clients: Mutex::new(BTreeMap::new()),
        derive,
        plan: Mutex::new(None),
        video_kbps: AtomicU32::new(0),
        height: AtomicU32::new(0),
        width: AtomicU32::new(0),
        hub: hub.clone(),
    });
    let task = tokio::spawn(run_source(state.clone()));
    Entry { state, task }
}

impl Hub {
    /// Creates the hub and starts one source task per stream. `adopted` are
    /// the streams managed from the status page. A name in the config file
    /// wins, unless that config stream was set aside on the page (`set_aside`).
    pub fn start(
        cfg: &Config,
        adopted: &BTreeMap<String, StreamConfig>,
        set_aside: &BTreeSet<String>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|hub| {
            let mut streams = BTreeMap::new();
            for (name, sc) in &cfg.streams {
                if set_aside.contains(name) {
                    info!(stream = %name, "config stream set aside: the status page manages it");
                    continue;
                }
                streams.insert(name.clone(), spawn_stream(hub, name, sc, false, None));
            }
            for (name, sc) in adopted {
                if streams.contains_key(name) {
                    warn!(stream = %name, "adopted stream ignored: the config file defines this name");
                    continue;
                }
                streams.insert(name.clone(), spawn_stream(hub, name, sc, true, None));
            }
            Self {
                streams: RwLock::new(streams),
                started: Instant::now(),
                next_client: AtomicU64::new(1),
                me: hub.clone(),
                wants: RwLock::new(Default::default()),
            }
        })
    }

    /// The streams the owner set up (derived streams left out).
    pub fn streams(&self) -> Vec<Arc<StreamState>> {
        self.streams.read().unwrap().values().filter(|e| e.state.derive.is_none()).map(|e| e.state.clone()).collect()
    }

    /// The conversions of one stream that exist now.
    pub fn derived_of(&self, base: &str) -> Vec<Arc<StreamState>> {
        self.streams
            .read()
            .unwrap()
            .values()
            .filter(|e| e.state.derive.as_ref().is_some_and(|d| d.base == base))
            .map(|e| e.state.clone())
            .collect()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.streams.read().unwrap().get(name).is_some_and(|e| e.state.derive.is_none())
    }

    /// Ends the conversions of a stream that is going away or changing.
    fn drop_derived(streams: &mut BTreeMap<String, Entry>, base: &str) {
        let names: Vec<String> = streams
            .iter()
            .filter(|(_, e)| e.state.derive.as_ref().is_some_and(|d| d.base == base))
            .map(|(n, _)| n.clone())
            .collect();
        for n in names {
            if let Some(e) = streams.remove(&n) {
                e.task.abort();
                e.state.info.send_replace(None);
            }
        }
    }

    /// Sets what RTSP clients accept: by client id, by `ip\nuser agent`, and
    /// by `ip\nuser agent\nstream` for one stream of such a client.
    pub fn set_wants(&self, by_tag: Vec<(String, Want)>, by_peer: Vec<(String, Want)>, by_peer_stream: Vec<(String, Want)>) {
        *self.wants.write().unwrap() = Wants {
            by_tag: by_tag.into_iter().collect(),
            by_peer: by_peer.into_iter().collect(),
            by_peer_stream: by_peer_stream.into_iter().collect(),
        };
    }

    /// What an RTSP client accepts on `stream`: its added client's choice (by
    /// tag), else the one set for its address and program on this stream,
    /// else the one set for all its streams.
    pub fn want_for(&self, tag: Option<&str>, peer: std::net::IpAddr, user_agent: &str, stream: &str) -> Want {
        let ua: String = user_agent.chars().filter(|c| !c.is_control()).take(80).collect();
        self.wants.read().unwrap().pick(tag, &format!("{peer}\n{ua}"), stream)
    }

    /// Ends the connections that match, on every stream and conversion, so
    /// they reconnect and pick up changed settings. `matches` gets the name
    /// of the stream the connection plays (for a conversion, the stream it
    /// is made from). Returns how many.
    pub fn kick(&self, matches: impl Fn(&str, &ClientStats) -> bool) -> usize {
        let mut n = 0;
        for e in self.streams.read().unwrap().values() {
            let base = e.state.derive.as_ref().map_or(e.state.name.as_str(), |d| d.base.as_str());
            for c in e.state.client_list() {
                if c.peer.port() != 0 && matches(base, &c) {
                    c.kick.notify_one();
                    n += 1;
                }
            }
        }
        n
    }

    /// Subscribes to `base` as `want` accepts it: the stream itself when it
    /// already fits (or when `want` accepts anything), else its conversion.
    /// A conversion is named after what it changes, so clients that need the
    /// same changes share it. That needs the stream's tracks (and for caps,
    /// its size and bitrate): a stream not seen yet is asked first.
    pub async fn subscribe_want(&self, base: &str, want: &Want, peer: SocketAddr, user_agent: &str) -> Option<Subscription> {
        if want.is_any() {
            return self.subscribe(base, peer, user_agent);
        }
        let st = self.get(base)?;
        if st.derive.is_some() {
            return self.subscribe(base, peer, user_agent);
        }
        let mut checking = None;
        let info = match st.info_now() {
            Some(i) => Some(i),
            None => {
                let mut s = self.subscribe(base, SocketAddr::from(([0, 0, 0, 0], 0)), "umfula (checking the format)")?;
                let i = s.wait_info(Duration::from_secs(st.cfg.stall_secs.max(5) + 5)).await;
                checking = Some(s);
                i
            }
        };
        let canon = match info {
            Some(info) => {
                // Size and bitrate show a few seconds after a stream starts.
                let caps = want.max_height.is_some() || want.max_kbps.is_some();
                let until = Instant::now() + Duration::from_secs(4);
                while caps && Instant::now() < until && (st.measured().height.is_none() || st.measured().video_kbps.is_none()) {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                let plan = convert::plan(&info, want, st.measured());
                if !plan.changes() {
                    return self.subscribe(base, peer, user_agent);
                }
                convert::canonical(&plan, want)
            }
            // Not answering: the conversion waits for it like any client would.
            None => want.clone(),
        };
        drop(checking);
        let want = &canon;
        let name = convert::derived_name(base, want);
        {
            let mut streams = self.streams.write().unwrap();
            if !streams.contains_key(&name) {
                let mut cfg = st.cfg.clone();
                cfg.on_demand = true;
                cfg.idle_secs = cfg.idle_secs.max(10);
                let derive = Derive { base: base.to_string(), want: want.clone() };
                streams.insert(name.clone(), spawn_stream(&self.me, &name, &cfg, false, Some(derive)));
                info!(stream = %name, "conversion set up");
            }
        }
        self.subscribe(&name, peer, user_agent)
    }

    /// The adopted streams, as they are saved.
    pub fn adopted(&self) -> BTreeMap<String, StreamConfig> {
        self.streams
            .read()
            .unwrap()
            .values()
            .filter(|e| e.state.adopted)
            .map(|e| (e.state.name.clone(), e.state.cfg.clone()))
            .collect()
    }

    /// Adds an adopted stream while running.
    pub fn add(&self, name: &str, cfg: &StreamConfig) -> Result<(), String> {
        let mut streams = self.streams.write().unwrap();
        if streams.contains_key(name) {
            return Err(format!("a stream named {name} already exists"));
        }
        streams.insert(name.to_string(), spawn_stream(&self.me, name, cfg, true, None));
        info!(stream = %name, "stream adopted");
        Ok(())
    }

    /// Points a name at a new source, whatever it was before, and disconnects
    /// its clients (they reconnect to the same URL and get the new source).
    pub fn set(&self, name: &str, cfg: &StreamConfig, adopted: bool) {
        let mut streams = self.streams.write().unwrap();
        if let Some(old) = streams.remove(name) {
            old.task.abort();
            old.state.info.send_replace(None);
        }
        Self::drop_derived(&mut streams, name);
        streams.insert(name.to_string(), spawn_stream(&self.me, name, cfg, adopted, None));
        info!(stream = %name, "stream source changed");
    }

    pub fn get(&self, name: &str) -> Option<Arc<StreamState>> {
        Some(self.streams.read().unwrap().get(name)?.state.clone())
    }

    /// Drops a stream of any kind and disconnects its clients. Used when a
    /// stream is renamed or a config stream is set aside.
    pub fn drop_stream(&self, name: &str) -> bool {
        let mut streams = self.streams.write().unwrap();
        Self::drop_derived(&mut streams, name);
        let Some(entry) = streams.remove(name) else {
            return false;
        };
        drop(streams);
        entry.task.abort();
        entry.state.info.send_replace(None);
        info!(stream = %name, "stream dropped");
        true
    }

    /// Removes an adopted stream and disconnects its clients.
    pub fn remove(&self, name: &str) -> Result<(), String> {
        let mut streams = self.streams.write().unwrap();
        match streams.get(name) {
            None => return Err(format!("no stream named {name}")),
            Some(e) if !e.state.adopted => {
                return Err(format!("{name} is defined in the config file; remove it there"));
            }
            Some(_) => {}
        }
        let entry = streams.remove(name).expect("checked above");
        Self::drop_derived(&mut streams, name);
        entry.task.abort();
        // Clients watch the track description; a change ends them.
        entry.state.info.send_replace(None);
        info!(stream = %name, "stream removed");
        Ok(())
    }

    pub fn subscribe(&self, name: &str, peer: SocketAddr, user_agent: &str) -> Option<Subscription> {
        let st = self.streams.read().unwrap().get(name)?.state.clone();
        let client = Arc::new(ClientStats {
            id: self.next_client.fetch_add(1, Ordering::Relaxed),
            peer,
            // Shown on the status page: keep it short and printable.
            user_agent: user_agent.chars().filter(|c| !c.is_control()).take(80).collect(),
            tag: std::sync::OnceLock::new(),
            connected: Instant::now(),
            playing: AtomicBool::new(false),
            bytes: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            key_requests: AtomicU64::new(0),
            kick: Notify::new(),
            want_kbps: AtomicU32::new(0),
        });
        st.clients.lock().unwrap().insert(client.id, client.clone());
        st.subscribers.fetch_add(1, Ordering::Relaxed);
        st.wake.notify_one();
        Some(Subscription {
            client,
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
        let ended = match &st.derive {
            Some(d) => crate::converter::run(&st, d).await,
            None => run_session(&st, &mut clocks).await,
        };
        // Old frames must not reach a client that joins after a reconnect.
        st.key_cache.lock().unwrap().clear();
        match ended {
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

/// Connects to a source and reads what it offers: the session, the tracks
/// umfula can relay, and for each source stream its track index.
async fn open_source(
    name: &str,
    cfg: &StreamConfig,
) -> anyhow::Result<(Session<Described>, Vec<Track>, Vec<Option<usize>>)> {
    let mut url = url::Url::parse(&cfg.source)?;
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
    let connect = Duration::from_secs(cfg.stall_secs.max(5));
    let session = tokio::time::timeout(connect, Session::describe(url, options))
        .await
        .map_err(|_| anyhow!("timed out connecting"))?
        .context("DESCRIBE failed")?;

    let descs = sdp::parse_media(std::str::from_utf8(session.sdp()).unwrap_or(""));
    let mut tracks: Vec<Track> = Vec::new();
    let mut track_of_stream: Vec<Option<usize>> = Vec::new();
    for (i, s) in session.streams().iter().enumerate() {
        let Some(codec) = classify(s.media(), s.encoding_name()) else {
            debug!(stream = %name, "skipping {} {}", s.media(), s.encoding_name());
            track_of_stream.push(None);
            continue;
        };
        let pt = s.rtp_payload_type();
        let desc = descs
            .get(i)
            .filter(|d| d.payload_type == pt)
            .or_else(|| descs.iter().find(|d| d.payload_type == pt && d.media == s.media()));
        if desc.is_some_and(|d| sdp::is_backchannel(d, &descs)) {
            debug!(stream = %name, "skipping the backchannel: {} {}", s.media(), s.encoding_name());
            track_of_stream.push(None);
            continue;
        }
        let fmtp = sdp::out_fmtp(codec, desc.and_then(|d| d.fmtp.as_deref()));
        if codec == Codec::Aac && fmtp.is_none() {
            debug!(stream = %name, "skipping AAC track without a config");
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
    Ok((session, tracks, track_of_stream))
}

/// Checks that a source answers and has something to relay, without playing
/// it. Returns the track labels. The first line of the error is safe to show.
pub async fn probe(cfg: &StreamConfig) -> Result<Vec<String>, String> {
    match open_source("probe", cfg).await {
        Ok((_, tracks, _)) => Ok(tracks.iter().map(Track::label).collect()),
        Err(e) => Err(friendly(&format!("{e:#}"))),
    }
}

/// Identifies a video frame by its picture data alone. Parameter sets, SEI and
/// delimiters are left out because restreamers add and drop those; the slices
/// themselves pass through a restreamer byte for byte. Small frames are
/// skipped: two cameras looking at still scenes can produce the same tiny
/// "nothing changed" frame.
pub fn frame_mark(codec: Codec, frame: &[u8]) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut picture_bytes = 0;
    for nal in crate::rtp::nal_units(frame) {
        let is_picture = match codec {
            Codec::H264 => matches!(nal[0] & 0x1f, 1..=5),
            Codec::H265 => (nal[0] >> 1) & 0x3f < 32,
            _ => false,
        };
        if is_picture {
            nal.hash(&mut hasher);
            picture_bytes += nal.len();
        }
    }
    (picture_bytes >= 96).then(|| hasher.finish())
}

/// Connects to a source that is not in the hub and collects frame marks of
/// its video for `window`. Fails like `probe` when the source refuses.
pub async fn sample_source(cfg: &StreamConfig, window: Duration) -> Result<HashSet<u64>, String> {
    let run = async {
        let (mut session, tracks, track_of_stream) = open_source("compare", cfg).await?;
        let (stream_i, codec) = track_of_stream
            .iter()
            .enumerate()
            .find_map(|(i, t)| {
                let track = &tracks[(*t)?];
                track.is_video().then_some((i, track.codec))
            })
            .ok_or_else(|| anyhow!("source has no video track"))?;
        let format = FrameFormat {
            parameter_set_insertion: ParameterSetInsertion::EachKeyFrame,
            ..FrameFormat::MP4
        };
        session
            .setup(stream_i, SetupOptions::default().frame_format(format))
            .await
            .context("SETUP failed")?;
        let play = PlayOptions::default().initial_timestamp(InitialTimestampPolicy::Permissive);
        let mut demuxed = session.play(play).await.context("PLAY failed")?.demuxed()?;
        let mut marks = HashSet::new();
        let end = tokio::time::Instant::now() + window;
        while let Ok(Some(item)) = tokio::time::timeout_at(end, demuxed.next()).await {
            if let CodecItem::VideoFrame(f) = item?
                && let Some(mark) = frame_mark(codec, f.data())
            {
                marks.insert(mark);
            }
        }
        anyhow::Ok(marks)
    };
    run.await.map_err(|e| friendly(&format!("{e:#}")))
}

fn friendly(error: &str) -> String {
    let msg = error.lines().next().unwrap_or("failed").to_string();
    if msg.contains(" 401 ") {
        "the camera rejected the user name or password".to_string()
    } else if msg.contains(" 404 ") {
        "the camera has no stream at this path".to_string()
    } else {
        msg
    }
}

impl Hub {
    /// Collects frame marks of a stream that is in the hub, for `window`.
    /// This counts as a client, so an on-demand source connects for it.
    pub async fn sample_stream(&self, name: &str, window: Duration) -> HashSet<u64> {
        let mut marks = HashSet::new();
        let nowhere = SocketAddr::from(([0, 0, 0, 0], 0));
        let Some(mut sub) = self.subscribe(name, nowhere, "umfula (comparing sources)") else {
            return marks;
        };
        let end = tokio::time::Instant::now() + window;
        let info = tokio::time::timeout_at(end, sub.info.wait_for(|i| i.is_some())).await;
        let Ok(Ok(info)) = info.map(|r| r.map(|i| i.clone())) else {
            return marks;
        };
        let Some(info) = info else { return marks };
        loop {
            match tokio::time::timeout_at(end, sub.rx.recv()).await {
                Ok(Ok(item)) => {
                    if let Item::Frame { track, data, .. } = &*item
                        && let Some(t) = info.tracks.get(*track)
                        && t.is_video()
                        && let Some(mark) = frame_mark(t.codec, data)
                    {
                        marks.insert(mark);
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                _ => return marks,
            }
        }
    }
}

/// One connection to the source. Returns `Ok` when it was closed because no
/// client is watching, `Err` when the source failed.
async fn run_session(st: &Arc<StreamState>, clocks: &mut Vec<TrackClock>) -> anyhow::Result<()> {
    let (mut session, tracks, track_of_stream) = open_source(&st.name, &st.cfg).await?;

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
    let mut video_bytes: u64 = 0;
    let mut rate = RateMeter::default();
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
                let mut video = false;
                if let Item::Frame { data, track, key, .. } = &out {
                    st.frames.fetch_add(1, Ordering::Relaxed);
                    video = info.tracks[*track].is_video();
                    if video {
                        st.video_frames.fetch_add(1, Ordering::Relaxed);
                        video_bytes += data.len() as u64;
                        if *key && let Some((w, h)) = convert::size_of(info.tracks[*track].codec, data) {
                            st.height.store(h, Ordering::Relaxed);
                            st.width.store(w, Ordering::Relaxed);
                        }
                    }
                    st.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                }
                st.publish(out, video);
            }
            _ = tick.tick() => {
                if let Some(k) = rate.add(std::mem::take(&mut video_bytes)) {
                    st.video_kbps.store(k, Ordering::Relaxed);
                }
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

/// Video bitrate over the last 8 seconds, from bytes counted each second.
#[derive(Default)]
pub(crate) struct RateMeter {
    window: std::collections::VecDeque<u64>,
}

impl RateMeter {
    /// Adds one second of bytes; the rate once 3 seconds are in.
    pub(crate) fn add(&mut self, bytes: u64) -> Option<u32> {
        self.window.push_back(bytes);
        if self.window.len() > 8 {
            self.window.pop_front();
        }
        (self.window.len() >= 3).then(|| {
            let total: u64 = self.window.iter().sum();
            (total * 8 / 1000 / self.window.len() as u64) as u32
        })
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
    fn a_stream_of_a_client_can_have_its_own_format() {
        let want = |s: &str| Want::parse(s).unwrap();
        let w = Wants {
            by_tag: [("ab12".to_string(), want("h264"))].into(),
            by_peer: [("192.0.2.5\nnvr".to_string(), want("h265"))].into(),
            // An empty spec: this stream as it is, whatever the client-wide choice.
            by_peer_stream: [("192.0.2.5\nnvr\nyard".to_string(), want("")), ("192.0.2.5\nnvr\ndoor".to_string(), want("h264.720p"))].into(),
        };
        assert_eq!(w.pick(None, "192.0.2.5\nnvr", "door").spec(), "h264.720p");
        assert!(w.pick(None, "192.0.2.5\nnvr", "yard").is_any());
        assert_eq!(w.pick(None, "192.0.2.5\nnvr", "garage").spec(), "h265");
        assert!(w.pick(None, "192.0.2.9\nvlc", "door").is_any());
        // An added client's own choice wins.
        assert_eq!(w.pick(Some("ab12"), "192.0.2.5\nnvr", "door").spec(), "h264");
    }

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
    fn frame_marks_ignore_parameter_sets() {
        fn frame(nals: &[&[u8]]) -> Vec<u8> {
            let mut f = Vec::new();
            for n in nals {
                f.extend_from_slice(&(n.len() as u32).to_be_bytes());
                f.extend_from_slice(n);
            }
            f
        }
        let mut slice = vec![0x65u8];
        slice.extend((0..600u32).map(|i| (i % 251) as u8));
        let (sps, pps, sei): (&[u8], &[u8], &[u8]) = (&[0x67, 1, 2, 3], &[0x68, 4], &[0x06, 9, 9]);
        let bare = frame(&[&slice]);
        let with_sets = frame(&[sps, pps, sei, &slice]);
        let mark = frame_mark(Codec::H264, &bare);
        assert!(mark.is_some());
        assert_eq!(mark, frame_mark(Codec::H264, &with_sets));
        let mut other = slice.clone();
        other[300] ^= 1;
        assert_ne!(mark, frame_mark(Codec::H264, &frame(&[&other])));
        // Too small to tell cameras apart.
        let tiny: &[u8] = &[0x41, 1, 2, 3];
        assert_eq!(frame_mark(Codec::H264, &frame(&[tiny])), None);
        assert_eq!(frame_mark(Codec::Aac, &bare), None);
    }

    /// Live check, needs two reachable sources:
    /// UMFULA_TEST_A=rtsp://... UMFULA_TEST_B=rtsp://... cargo test live_compare -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn live_compare() {
        let a = std::env::var("UMFULA_TEST_A").unwrap();
        let b = std::env::var("UMFULA_TEST_B").unwrap();
        let mut cfg = Config::default();
        cfg.streams.insert("b".into(), StreamConfig::with_source(b));
        let hub = Hub::start(&cfg, &BTreeMap::new(), &BTreeSet::new());
        let window = Duration::from_secs(6);
        let a = StreamConfig::with_source(a);
        let (ma, mb) = tokio::join!(
            sample_source(&a, window),
            hub.sample_stream("b", window)
        );
        let ma = ma.unwrap();
        println!("A {} marks, B {} marks, shared {}", ma.len(), mb.len(), ma.intersection(&mb).count());
    }

    #[test]
    fn key_cache_burst_has_an_age_limit() {
        let frame = |key| Arc::new(Item::Frame { track: 0, timestamp: 0, key, data: Bytes::from_static(b"x") });
        let mut c = KeyCache::default();
        c.push(&frame(true), true);
        c.push(&frame(false), true);
        let limit = Some(Duration::from_secs(4));
        assert_eq!(c.burst(limit).len(), 2);
        // The same group, its key frame 5 s old: a live client waits for the next key frame.
        c.key_at = Some(Instant::now() - Duration::from_secs(5));
        assert!(c.burst(limit).is_empty());
        assert_eq!(c.burst(None).len(), 2);
        // The next key frame starts a fresh group, young again.
        c.push(&frame(true), true);
        assert_eq!(c.burst(limit).len(), 1);
    }

    #[test]
    fn key_cache_holds_one_group_of_pictures() {
        fn frame(track: usize, key: bool, len: usize) -> Arc<Item> {
            Arc::new(Item::Frame { track, timestamp: 0, key, data: Bytes::from(vec![0u8; len]) })
        }
        let mut c = KeyCache::default();
        // Nothing is kept before the first key frame.
        c.push(&frame(0, false, 10), true);
        c.push(&frame(1, false, 10), false);
        assert!(c.items.is_empty());
        c.push(&frame(0, true, 100), true);
        c.push(&frame(1, false, 10), false);
        c.push(&frame(0, false, 20), true);
        assert_eq!((c.items.len(), c.bytes), (3, 130));
        // An audio frame flagged as key does not start a new group.
        c.push(&frame(1, true, 10), false);
        assert_eq!(c.items.len(), 4);
        // The next key frame replaces the group.
        c.push(&frame(0, true, 50), true);
        assert_eq!((c.items.len(), c.bytes), (1, 50));
        // Overflow empties the cache until the next key frame.
        c.push(&frame(0, false, KEY_CACHE_MAX_BYTES), true);
        assert!(c.items.is_empty());
        c.push(&frame(0, false, 10), true);
        assert!(c.items.is_empty());
        c.push(&frame(0, true, 10), true);
        assert_eq!(c.items.len(), 1);
    }

    #[test]
    fn classify_known_codecs() {
        assert_eq!(classify("video", "h265"), Some(Codec::H265));
        assert_eq!(classify("audio", "mpeg4-generic"), Some(Codec::Aac));
        assert_eq!(classify("audio", "opus"), Some(Codec::Passthrough));
        assert_eq!(classify("application", "vnd.onvif.metadata"), None);
        assert_eq!(classify("video", "jpeg"), None);
    }

    #[test]
    fn key_ask_answers() {
        let asked = Instant::now();
        let ms = Duration::from_millis;
        // Came at once, the camera's own was 3 s away: answered.
        assert_eq!(judge_key_ask(true, Some(ms(300)), asked, Some(asked + ms(3000))), KeyAnswer::Answered);
        assert_eq!(judge_key_ask(true, Some(ms(300)), asked, None), KeyAnswer::Answered);
        // Its own was due before then: tells nothing.
        assert_eq!(judge_key_ask(true, Some(ms(900)), asked, Some(asked + ms(800))), KeyAnswer::Inconclusive);
        // Too late, none, or the session failed: missed.
        assert_eq!(judge_key_ask(true, Some(ms(2500)), asked, None), KeyAnswer::Missed);
        assert_eq!(judge_key_ask(true, None, asked, Some(asked + ms(5000))), KeyAnswer::Missed);
        assert_eq!(judge_key_ask(false, Some(ms(100)), asked, None), KeyAnswer::Missed);
    }
}
