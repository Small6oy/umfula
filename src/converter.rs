//! The task behind a derived stream (`<base>@<spec>`): reads the base
//! stream, copies the tracks that already fit, sends the others through the
//! `umfula-conv` helper and publishes the result like any other stream.
//!
//! It runs only while the derived stream has clients (the hub's on-demand
//! rule), so the helper, and the base stream's subscription, exist only
//! while someone is receiving the converted stream.
//!
//! Helper protocol (integers little-endian), see connectors/conv:
//! - umfula -> helper: one JSON line describing the converted tracks, then
//!   frames `[u8 id][u8 flags][u64 pts][u32 len][data]` (video Annex-B in
//!   90 kHz, audio one raw frame in its input clock). Flags bit 1 marks a
//!   control message instead of a frame: `data` = new video bitrate in
//!   kbit/s (u32), for adaptive conversions (`abr`).
//! - helper -> umfula: `1` packet `[u8 id][u8 flags][u64 pts][u32 len][data]`
//!   (audio pts in its output clock), `2` config `[u8 id][u32 len][data]`
//!   (AAC AudioSpecificConfig), `3` note `[u32 len][text]`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use bytes::Bytes;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast::error::RecvError, mpsc};
use tracing::{debug, info};

use crate::convert::{self, AudioCodec, Plan, Step, Unwrap};
use crate::hub::{Derive, Item, SourceState, StreamInfo, StreamState, Track};

const HELPER: &str = "umfula-conv";

/// How a conversion's own subscription to its base stream is labelled
/// (the page leaves it out of the client list).
pub const SUBSCRIBER: &str = "umfula conversion";

pub fn helper_path() -> PathBuf {
    std::env::var_os("UMFULA_CONNECTORS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/local/libexec/umfula/bin"))
        .join(HELPER)
}

/// True when this build has the converter.
pub fn available() -> bool {
    helper_path().is_file()
}

fn vaapi_device() -> String {
    std::env::var("UMFULA_VAAPI_DEVICE").unwrap_or_else(|_| "/dev/dri/renderD128".into())
}

/// What happens to one base track inside the running conversion.
struct Lane {
    step: Step,
    /// Index of the track in the derived stream (None: dropped).
    out: Option<usize>,
    /// The derived stream's track, once known (converted video waits for its
    /// first key frame, AAC for its config).
    track: Option<Track>,
    /// Helper track id for converted tracks.
    helper_id: Option<u8>,
    unwrap: Unwrap,
    /// Converted video: skip input until a key frame (start, after a loss).
    need_key: bool,
    in_rate: u32,
}

enum FromHelper {
    Packet { id: u8, key: bool, pts: u64, data: Vec<u8> },
    Config { id: u8, data: Vec<u8> },
    Note(String),
}

pub async fn run(st: &Arc<StreamState>, d: &Derive) -> anyhow::Result<()> {
    let hub = st.hub().ok_or_else(|| anyhow!("umfula is stopping"))?;
    let nowhere = SocketAddr::from(([0, 0, 0, 0], 0));
    let label = format!("{SUBSCRIBER} ({})", d.want.describe());
    let mut sub = hub.subscribe(&d.base, nowhere, &label).ok_or_else(|| anyhow!("stream {} is gone", d.base))?;
    let base = sub.stream.clone();
    let wait = Duration::from_secs(base.cfg.stall_secs.max(5) + 5);
    let info = sub.wait_info(wait).await.ok_or_else(|| anyhow!("{} sends nothing", d.base))?;
    sub.info.mark_unchanged();

    // The plan depends on the source's size and bitrate: give a stream that
    // just started a few seconds to show them.
    let wants_measure = d.want.max_height.is_some() || d.want.max_kbps.is_some() || !d.want.video.is_empty();
    let until = Instant::now() + Duration::from_secs(5);
    while wants_measure && Instant::now() < until {
        let m = base.measured();
        if m.video_kbps.is_some() && m.height.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let mut plan = convert::plan(&info, &d.want, base.measured());
    // Adaptive: start at what the viewers ask (they register right after subscribing), but not above
    // what the source gives at this size (the plan's own rate): more bits would not add picture.
    let mut abr_kbps = 0u32;
    let mut abr_ceiling = 0u32;
    if d.want.adaptive {
        for s in plan.steps.iter_mut() {
            if let Step::Video { kbps, .. } = s {
                abr_ceiling = *kbps;
                if let Some(k) = st.requested_kbps() {
                    *kbps = clamp_kbps(k).min(abr_ceiling);
                }
                abr_kbps = *kbps;
            }
        }
    }
    *st.plan.lock().unwrap() = Some(convert::summary(&info, &plan));

    let mut lanes: Vec<Lane> = Vec::new();
    let mut helper_tracks = Vec::new();
    let mut next_out = 0;
    for (i, (t, step)) in info.tracks.iter().zip(&plan.steps).enumerate() {
        let out = (!matches!(step, Step::Drop { .. })).then(|| {
            next_out += 1;
            next_out - 1
        });
        let mut lane = Lane {
            step: step.clone(),
            out,
            track: matches!(step, Step::Copy).then(|| t.clone()),
            helper_id: None,
            unwrap: Unwrap::default(),
            need_key: true,
            in_rate: t.clock_rate.max(1),
        };
        match step {
            Step::Video { to, max_height, kbps, .. } => {
                let id = helper_tracks.len() as u8;
                lane.helper_id = Some(id);
                helper_tracks.push(json!({
                    "id": id, "kind": "video",
                    "in": { "codec": if t.codec == crate::hub::Codec::H265 { "h265" } else { "h264" } },
                    "out": { "codec": to.token(), "bitrate_kbps": kbps, "max_height": max_height },
                }));
            }
            Step::Audio { to, rate, channels, .. } => {
                let id = helper_tracks.len() as u8;
                lane.helper_id = Some(id);
                let enc = t.rtpmap.as_deref().and_then(|r| r.split('/').next()).unwrap_or("").to_ascii_lowercase();
                let codec = if t.codec == crate::hub::Codec::Aac { "aac".to_string() } else { enc };
                let config = t.fmtp.as_deref().and_then(|f| crate::sdp::fmtp_param(f, "config"));
                let in_ch: u32 = t.rtpmap.as_deref().and_then(|r| r.split('/').nth(2)).and_then(|c| c.parse().ok()).unwrap_or(1);
                helper_tracks.push(json!({
                    "id": id, "kind": "audio",
                    "in": { "codec": codec, "rate": t.clock_rate, "channels": in_ch, "config": config },
                    "out": { "codec": to.token(), "rate": rate, "channels": channels,
                             "bitrate_kbps": if *to == AudioCodec::Opus { 32 } else { 64 } },
                }));
            }
            _ => {}
        }
        let _ = i;
        lanes.push(lane);
    }
    if next_out == 0 {
        bail!("nothing left to send: every track was dropped");
    }

    let mut helper = if helper_tracks.is_empty() {
        None
    } else {
        Some(Helper::start(&st.name, json!({ "device": vaapi_device(), "tracks": helper_tracks })).await?)
    };
    info!(
        stream = %st.name,
        plan = %plan.steps.iter().map(|s| match s {
            Step::Copy => "copy".to_string(),
            Step::Drop { .. } => "drop".to_string(),
            Step::Video { to, kbps, max_height, .. } => format!("{}{} {} kbit/s", to.label(), max_height.map(|h| format!(" {h}p")).unwrap_or_default(), kbps),
            Step::Audio { to, rate, .. } => format!("{} {} Hz", to.label(), rate),
        }).collect::<Vec<_>>().join(", "),
        "conversion running"
    );

    let mut ready = false;
    let mut backlog = sub.start_live().into_iter();
    let stall = Duration::from_secs(base.cfg.stall_secs.max(5) + 5);
    let idle = Duration::from_secs(st.cfg.idle_secs);
    let mut last_out = Instant::now();
    let mut unwatched_since: Option<Instant> = None;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut out_video_bytes = 0u64;
    let mut rate = crate::hub::RateMeter::default();
    let started = Instant::now();

    loop {
        let event = if let Some(item) = backlog.next() {
            Event::Base(Ok(item))
        } else {
            let from_helper = async {
                match helper.as_mut() {
                    Some(h) => h.rx.recv().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                item = sub.rx.recv() => Event::Base(item),
                msg = from_helper => Event::Helper(msg),
                _ = sub.info.changed() => Event::BaseChanged,
                _ = tick.tick() => Event::Tick,
            }
        };
        match event {
            Event::Base(Ok(item)) => {
                feed(st, &mut lanes, &item, helper.as_mut(), ready, &mut out_video_bytes, &mut last_out);
            }
            Event::Base(Err(RecvError::Lagged(n))) => {
                st.dropped.fetch_add(n, Ordering::Relaxed);
                for l in lanes.iter_mut() {
                    l.need_key = true;
                }
            }
            Event::Base(Err(RecvError::Closed)) => bail!("{} ended", d.base),
            Event::BaseChanged => bail!("{} changed its tracks", d.base),
            Event::Helper(None) => {
                let why = helper.as_ref().map(|h| h.last_note()).unwrap_or_default();
                bail!("the converter stopped{}", if why.is_empty() { String::new() } else { format!(": {why}") });
            }
            Event::Helper(Some(msg)) => {
                match msg {
                    FromHelper::Note(text) => {
                        info!(stream = %st.name, "converter: {text}");
                    }
                    FromHelper::Config { id, data } => {
                        let idx = lanes_index(&lanes, id);
                        let l = &mut lanes[idx];
                        if let Step::Audio { to, rate, channels, .. } = l.step
                            && l.track.is_none()
                        {
                            l.track = convert::audio_track(&info.tracks[idx], to, rate, channels, Some(&data), &[]);
                        }
                    }
                    FromHelper::Packet { id, key, pts, data } => {
                        let idx = lanes_index(&lanes, id);
                        let l = &mut lanes[idx];
                        let Some(out) = l.out else { continue };
                        let (data, video) = match &l.step {
                            Step::Video { to, .. } => {
                                let (avcc, nals) = convert::annex_b_to_avcc(&data);
                                if l.track.is_none() {
                                    let params: Vec<Bytes> = nals.into_iter().filter(|n| convert::is_param(*to, n)).collect();
                                    if !key || params.is_empty() {
                                        continue;
                                    }
                                    l.track = Some(convert::video_track(&info.tracks[idx], *to, &params));
                                }
                                (avcc, true)
                            }
                            Step::Audio { to, rate, channels, .. } => {
                                if l.track.is_none() {
                                    // Opus and G.711 need no config.
                                    l.track = convert::audio_track(&info.tracks[idx], *to, *rate, *channels, None, &[]);
                                }
                                (data, false)
                            }
                            _ => continue,
                        };
                        if !ready {
                            if lanes.iter().any(|l| l.out.is_some() && l.track.is_none()) {
                                continue;
                            }
                            ready = true;
                            publish_info(st, &mut lanes);
                            info!(stream = %st.name, after_ms = started.elapsed().as_millis() as u64, "conversion live");
                        }
                        if video {
                            out_video_bytes += data.len() as u64;
                            st.video_frames.fetch_add(1, Ordering::Relaxed);
                        }
                        st.frames.fetch_add(1, Ordering::Relaxed);
                        st.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                        last_out = Instant::now();
                        st.publish(Item::Frame { track: out, timestamp: pts as u32, key: video && key, data: Bytes::from(data) }, video);
                    }
                }
                // Copy-only plans and plans whose tracks are all known become
                // live as soon as every lane is.
                if !ready && lanes.iter().all(|l| l.out.is_none() || l.track.is_some()) {
                    ready = true;
                    publish_info(st, &mut lanes);
                }
            }
            Event::Tick => {
                // Adaptive: follow the viewers' lowest ask.
                if abr_kbps > 0
                    && let Some(ask) = st.requested_kbps().map(|k| clamp_kbps(k).min(abr_ceiling))
                    && ask != abr_kbps
                    && let Some(h) = helper.as_mut()
                    && let Some(id) = lanes.iter().find(|l| matches!(l.step, Step::Video { .. })).and_then(|l| l.helper_id)
                    && h.control(id, ask)
                {
                    info!(stream = %st.name, from = abr_kbps, to = ask, "conversion bitrate follows the viewer");
                    abr_kbps = ask;
                    for l in lanes.iter_mut() {
                        if let Step::Video { kbps, .. } = &mut l.step {
                            *kbps = ask;
                        }
                    }
                    *st.plan.lock().unwrap() = Some(convert::summary(&info, &Plan { steps: lanes.iter().map(|l| l.step.clone()).collect() }));
                }
                if !ready && helper.is_none() {
                    ready = true;
                    publish_info(st, &mut lanes);
                }
                if let Some(k) = rate.add(std::mem::take(&mut out_video_bytes)) {
                    st.video_kbps.store(k, Ordering::Relaxed);
                }
                if last_out.elapsed() >= stall {
                    let why = helper.as_ref().map(|h| h.last_note()).unwrap_or_default();
                    bail!("no converted frames for {} s{}", stall.as_secs(), if why.is_empty() { String::new() } else { format!(" ({why})") });
                }
                if st.clients() == 0 {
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

enum Event {
    Base(Result<Arc<Item>, RecvError>),
    Helper(Option<FromHelper>),
    BaseChanged,
    Tick,
}

/// The bitrates an adaptive conversion takes (kbit/s): HomeKit asks as low as ~130.
fn clamp_kbps(k: u32) -> u32 {
    k.clamp(64, 50_000)
}

fn lanes_index(lanes: &[Lane], id: u8) -> usize {
    lanes.iter().position(|l| l.helper_id == Some(id)).unwrap_or(0)
}

fn publish_info(st: &Arc<StreamState>, lanes: &mut [Lane]) {
    // Converted audio may need a payload type no other track uses.
    let mut tracks: Vec<Track> = lanes.iter().filter(|l| l.out.is_some()).filter_map(|l| l.track.clone()).collect();
    for i in 0..tracks.len() {
        while tracks.iter().enumerate().any(|(j, t)| j != i && t.payload_type == tracks[i].payload_type) {
            let pt = tracks[i].payload_type;
            tracks[i].payload_type = if pt >= 127 { 96 } else { pt.max(95) + 1 };
        }
    }
    let changed = st.set_info(Arc::new(StreamInfo { tracks }));
    if changed {
        st.clear_key_cache();
    }
    st.connects.fetch_add(1, Ordering::Relaxed);
    st.set_state(SourceState::Live);
}

/// One base item into the derived stream: copied, dropped or sent to the helper.
fn feed(
    st: &Arc<StreamState>,
    lanes: &mut [Lane],
    item: &Arc<Item>,
    helper: Option<&mut Helper>,
    ready: bool,
    out_video_bytes: &mut u64,
    last_out: &mut Instant,
) {
    match &**item {
        Item::Frame { track, timestamp, key, data } => {
            let Some(l) = lanes.get_mut(*track) else { return };
            match &l.step {
                Step::Drop { .. } => {}
                Step::Copy => {
                    if !ready {
                        return;
                    }
                    let Some(out) = l.out else { return };
                    let video = l.track.as_ref().is_some_and(Track::is_video);
                    if video {
                        *out_video_bytes += data.len() as u64;
                        st.video_frames.fetch_add(1, Ordering::Relaxed);
                    }
                    st.frames.fetch_add(1, Ordering::Relaxed);
                    st.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                    *last_out = Instant::now();
                    st.publish(Item::Frame { track: out, timestamp: *timestamp, key: *key, data: data.clone() }, video);
                }
                Step::Video { .. } => {
                    if l.need_key {
                        if !*key {
                            return;
                        }
                        l.need_key = false;
                    }
                    let pts = l.unwrap.get(*timestamp);
                    let Some(h) = helper else { return };
                    if !h.send(l.helper_id.unwrap_or(0), *key, pts, convert::avcc_to_annex_b(data)) {
                        st.dropped.fetch_add(1, Ordering::Relaxed);
                        l.need_key = true;
                    }
                }
                Step::Audio { .. } => {
                    let pts = l.unwrap.get(*timestamp);
                    let Some(h) = helper else { return };
                    if !h.send(l.helper_id.unwrap_or(0), false, pts, data.to_vec()) {
                        st.dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        Item::SenderReport { track, ntp, timestamp } => {
            if !ready {
                return;
            }
            let Some(l) = lanes.get(*track) else { return };
            let Some(out) = l.out else { return };
            let ts = match &l.step {
                Step::Copy | Step::Video { .. } => *timestamp,
                Step::Audio { rate, .. } => {
                    let out_rate = if matches!(l.step, Step::Audio { to: AudioCodec::Opus, .. }) { 48_000 } else { *rate };
                    (l.unwrap.peek(*timestamp) as u128 * out_rate as u128 / l.in_rate as u128) as u32
                }
                Step::Drop { .. } => return,
            };
            st.publish(Item::SenderReport { track: out, ntp: *ntp, timestamp: ts }, false);
        }
    }
}

/// A running `umfula-conv`.
struct Helper {
    tx: mpsc::Sender<Vec<u8>>,
    rx: mpsc::Receiver<FromHelper>,
    note: Arc<Mutex<String>>,
    _child: tokio::process::Child,
}

impl Helper {
    async fn start(name: &str, header: serde_json::Value) -> anyhow::Result<Helper> {
        let path = helper_path();
        if !path.is_file() {
            bail!("the converter ({HELPER}) is not in this build of umfula");
        }
        let mut child = tokio::process::Command::new(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("starting {}", path.display()))?;
        let mut stdin = child.stdin.take().expect("piped");
        let mut stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");
        let mut line = serde_json::to_vec(&header)?;
        line.push(b'\n');
        stdin.write_all(&line).await.context("starting the converter")?;

        // Input: a queue that holds a cached group of pictures (sent in one
        // burst at the start, while the helper is still opening the GPU);
        // when the helper falls behind further, frames are dropped here
        // (video then waits for the next key frame).
        let (tx, mut wrx) = mpsc::channel::<Vec<u8>>(128);
        tokio::spawn(async move {
            while let Some(buf) = wrx.recv().await {
                if stdin.write_all(&buf).await.is_err() {
                    break;
                }
            }
        });

        let note = Arc::new(Mutex::new(String::new()));
        let stream = name.to_string();
        let err_note = note.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                debug!(stream = %stream, "{l}");
                let l = l.trim_start_matches("umfula-conv:").trim().to_string();
                if !l.is_empty() {
                    *err_note.lock().unwrap() = l;
                }
            }
        });

        let (otx, rx) = mpsc::channel::<FromHelper>(256);
        let msg_note = note.clone();
        tokio::spawn(async move {
            let res: anyhow::Result<()> = async {
                loop {
                    let kind = stdout.read_u8().await?;
                    let msg = match kind {
                        1 => {
                            let id = stdout.read_u8().await?;
                            let flags = stdout.read_u8().await?;
                            let pts = stdout.read_u64_le().await?;
                            let data = read_blob(&mut stdout).await?;
                            FromHelper::Packet { id, key: flags & 1 == 1, pts, data }
                        }
                        2 => {
                            let id = stdout.read_u8().await?;
                            let data = read_blob(&mut stdout).await?;
                            FromHelper::Config { id, data }
                        }
                        3 => {
                            let text = String::from_utf8_lossy(&read_blob(&mut stdout).await?).into_owned();
                            *msg_note.lock().unwrap() = text.clone();
                            FromHelper::Note(text)
                        }
                        other => bail!("unknown message {other} from the converter"),
                    };
                    if otx.send(msg).await.is_err() {
                        return Ok(());
                    }
                }
            }
            .await;
            if let Err(e) = res {
                debug!("converter output ended: {e:#}");
            }
        });
        Ok(Helper { tx, rx, note, _child: child })
    }

    /// Queues one frame; false when the helper is behind and it was dropped.
    fn send(&mut self, id: u8, key: bool, pts: u64, data: Vec<u8>) -> bool {
        let mut buf = Vec::with_capacity(data.len() + 14);
        buf.push(id);
        buf.push(key as u8);
        buf.extend_from_slice(&pts.to_le_bytes());
        buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        buf.extend_from_slice(&data);
        self.tx.try_send(buf).is_ok()
    }

    /// Asks the helper to encode track `id` at a new bitrate; false when its queue is full (try again).
    fn control(&mut self, id: u8, kbps: u32) -> bool {
        let mut buf = Vec::with_capacity(18);
        buf.push(id);
        buf.push(2);
        buf.extend_from_slice(&0u64.to_le_bytes());
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&kbps.to_le_bytes());
        self.tx.try_send(buf).is_ok()
    }

    fn last_note(&self) -> String {
        self.note.lock().unwrap().clone()
    }
}

async fn read_blob(r: &mut tokio::process::ChildStdout) -> anyhow::Result<Vec<u8>> {
    let len = r.read_u32_le().await? as usize;
    if len > 32 << 20 {
        bail!("converter sent a {len}-byte message");
    }
    let mut buf = vec![0; len];
    r.read_exact(&mut buf).await?;
    Ok(buf)
}
