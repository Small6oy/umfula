//! WebRTC output: live view in a browser, with no plugin and no re-encoding.
//!
//! Adding a WebRTC client gives it a play page (`/play/<id>`) and a WHEP
//! endpoint (`/whep/<id>`, RFC 9725) that any WHEP player can use. Nothing
//! runs until someone opens it: each viewer gets one task and one UDP
//! socket, and the stream is only subscribed once the browser is connected.
//! When the viewer leaves, both are gone again.
//!
//! umfula is an ICE-lite peer with one host candidate (the address the
//! viewer reaches it on), so it suits a LAN or a VPN, not the internet.
//! Video is passed through as the camera sends it (H.264 plays everywhere;
//! H.265 only where the browser can decode it). Audio is passed through
//! when it is G.711 or Opus; AAC and L16 need re-encoding, which is a later
//! step.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use str0m::change::SdpOffer;
use str0m::format::Codec as RtcCodec;
use str0m::media::{Frequency, KeyframeRequest, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};
use tokio::net::UdpSocket;
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, info};

use crate::clients::ClientConfig;
use super::video::{self, Timeline, param_sets};
use crate::hub::{Codec, Hub, Item, StreamInfo, Subscription, Track};

/// A viewer that has not connected by then is given up.
const CONNECT_LIMIT: Duration = Duration::from_secs(20);
/// A browser that lost its picture asks for a key frame (PLI/FIR), and keeps
/// asking until one comes. It gets the hub's frames since the last key frame
/// again at most this often.
const REPLAY_EVERY: Duration = Duration::from_secs(1);
/// At most this many viewers per WebRTC client at once.
const MAX_VIEWERS: usize = 8;

pub struct WebRtc {
    hub: Arc<Hub>,
    clients: Mutex<HashMap<String, Entry>>,
}

struct Entry {
    cfg: ClientConfig,
    viewers: HashMap<String, Viewer>,
}

struct Viewer {
    from: IpAddr,
    since: Instant,
    task: tokio::task::AbortHandle,
}

/// Why an offer was refused, with the HTTP status to answer.
pub struct Refused(pub u16, pub String);

impl WebRtc {
    pub fn new(hub: Arc<Hub>) -> Arc<Self> {
        Arc::new(Self { hub, clients: Mutex::new(HashMap::new()) })
    }

    /// Adding the client: the play page and endpoint now exist. Nothing runs.
    pub fn start(&self, c: &ClientConfig) {
        let mut map = self.clients.lock().unwrap();
        let viewers = map.remove(&c.id).map(|e| e.viewers).unwrap_or_default();
        map.insert(c.id.clone(), Entry { cfg: c.clone(), viewers });
    }

    /// Removing the client ends its viewers. A changed client (new stream)
    /// ends them too, so they reconnect to the new stream.
    pub fn stop(&self, id: &str) {
        if let Some(e) = self.clients.lock().unwrap().remove(id) {
            for v in e.viewers.values() {
                v.task.abort();
            }
        }
    }

    /// Every stream has a live view of its own, under the stream's name:
    /// nothing has to be added first. Made the first time it is asked for.
    fn ensure(&self, id: &str) {
        let mut map = self.clients.lock().unwrap();
        if !map.contains_key(id) && self.hub.get(id).is_some() {
            map.insert(id.to_string(), Entry { cfg: ClientConfig::for_stream(id, "webrtc"), viewers: HashMap::new() });
        }
    }

    pub fn name(&self, id: &str) -> Option<String> {
        self.ensure(id);
        self.clients.lock().unwrap().get(id).map(|e| e.cfg.name.clone())
    }

    pub fn status(&self, id: &str) -> Value {
        let map = self.clients.lock().unwrap();
        let Some(e) = map.get(id) else { return json!({ "viewers": [] }) };
        let viewers: Vec<Value> = e
            .viewers
            .values()
            .map(|v| json!({ "from": v.from.to_string(), "secs": v.since.elapsed().as_secs() }))
            .collect();
        json!({ "play": format!("/play/{id}"), "whep": format!("/whep/{id}"), "viewers": viewers })
    }

    /// Ends one viewer (WHEP `DELETE`).
    pub fn hang_up(&self, id: &str, session: &str) -> bool {
        let mut map = self.clients.lock().unwrap();
        match map.get_mut(id).and_then(|e| e.viewers.remove(session)) {
            Some(v) => {
                v.task.abort();
                true
            }
            None => false,
        }
    }

    /// Answers a viewer's SDP offer and starts its session. Returns the
    /// session id and the SDP answer.
    pub async fn offer(self: &Arc<Self>, id: &str, from: IpAddr, offer: &str) -> Result<(String, String), Refused> {
        self.ensure(id);
        let (cfg, count) = {
            let map = self.clients.lock().unwrap();
            let e = map.get(id).ok_or_else(|| Refused(404, "no stream or WebRTC client with this name".into()))?;
            (e.cfg.clone(), e.viewers.len())
        };
        if count >= MAX_VIEWERS {
            return Err(Refused(503, format!("already {MAX_VIEWERS} viewers on this client")));
        }
        let info = self.stream_info(&cfg).await?;
        // What this browser can play; a stream that does not fit is converted.
        let (stream, info) = self.converted(&cfg, info, offer).await?;
        let mut plan = Plan::of(&info).ok_or_else(|| Refused(415, format!("{} has no H.264 or H.265 video", cfg.stream)))?;

        let offer = SdpOffer::from_sdp_string(offer).map_err(|e| Refused(400, format!("bad SDP offer: {e}")))?;
        let mut rtc_cfg = RtcConfig::new().set_ice_lite(true).clear_codecs();
        rtc_cfg = match plan.video.codec {
            Codec::H265 => rtc_cfg.enable_h265(true),
            _ => rtc_cfg.enable_h264(true),
        };
        rtc_cfg = match plan.audio.map(|(_, a)| a) {
            Some(AudioKind::Pcmu) => rtc_cfg.enable_pcmu(true, false),
            Some(AudioKind::Pcma) => rtc_cfg.enable_pcma(true, false),
            Some(AudioKind::Opus) => rtc_cfg.enable_opus(true, false),
            // No audio to send. An audio section that is refused with no
            // codec at all is invalid SDP for some peers, so accept it with
            // Opus and just never send on it.
            None => rtc_cfg.enable_opus(true, false),
        };
        let mut rtc = rtc_cfg.build(Instant::now());

        let ip = local_ip_towards(from).map_err(|e| Refused(500, format!("no local address towards {from}: {e}")))?;
        let socket = UdpSocket::bind(SocketAddr::new(ip, 0))
            .await
            .map_err(|e| Refused(500, format!("UDP socket: {e}")))?;
        let local = socket.local_addr().map_err(|e| Refused(500, e.to_string()))?;
        let candidate = Candidate::host(local, "udp").map_err(|e| Refused(500, format!("ICE candidate: {e}")))?;
        rtc.add_local_candidate(candidate);
        let answer = rtc
            .sdp_api()
            .accept_offer(offer)
            .map_err(|e| Refused(400, format!("cannot answer this offer: {e}")))?
            .to_sdp_string();
        let wanted = if plan.video.codec == Codec::H265 { "H265/90000" } else { "H264/90000" };
        if !answer.to_ascii_uppercase().contains(wanted) {
            let what = if plan.video.codec == Codec::H265 { "H.265" } else { "H.264" };
            return Err(Refused(415, format!("this browser cannot play {what}, which is what {} sends", cfg.stream)));
        }

        plan.mids = answer_mids(&answer);
        let session = format!("{:016x}", rand::random::<u64>());
        let this = self.clone();
        let (cid, sid) = (cfg.id.clone(), session.clone());
        // Registered before it runs, so a quick hang-up finds it.
        let mut map = self.clients.lock().unwrap();
        let Some(entry) = map.get_mut(id) else { return Err(Refused(404, "client removed".into())) };
        let task = tokio::spawn(async move {
            let label = format!("WebRTC: {}", cfg.name);
            match run(&this.hub, &stream, &label, rtc, socket, plan, from).await {
                Ok(()) => debug!(client = %cfg.name, "viewer left"),
                Err(e) => debug!(client = %cfg.name, "viewer session ended: {e}"),
            }
            if let Some(e) = this.clients.lock().unwrap().get_mut(&cid) {
                e.viewers.remove(&sid);
            }
        });
        entry.viewers.insert(session.clone(), Viewer { from, since: Instant::now(), task: task.abort_handle() });
        info!(client = %entry.cfg.name, viewer = %from, "WebRTC viewer joining");
        Ok((session, answer))
    }

    /// The stream to send this viewer and what it carries: the stream
    /// itself, or its conversion when the browser cannot play it as it is.
    async fn converted(&self, cfg: &ClientConfig, info: Arc<StreamInfo>, offer: &str) -> Result<(String, Arc<StreamInfo>), Refused> {
        use crate::convert::{AudioCodec, VideoCodec, Want};
        let up = offer.to_ascii_uppercase();
        let mut can = Want::default();
        can.video.push(VideoCodec::H264);
        if up.contains("H265/90000") {
            can.video.push(VideoCodec::H265);
        }
        for (name, codec) in [("OPUS/48000", AudioCodec::Opus), ("PCMU/8000", AudioCodec::Pcmu), ("PCMA/8000", AudioCodec::Pcma)] {
            if up.contains(name) {
                can.audio.push(codec);
            }
        }
        let want = Want::merge(&can, &cfg.own_want());
        let measured = self.hub.get(&cfg.stream).map(|s| s.measured()).unwrap_or_default();
        if !crate::convert::plan(&info, &want, measured).changes() {
            return Ok((cfg.stream.clone(), info));
        }
        let mut sub = self
            .hub
            .subscribe_want(&cfg.stream, &want, nowhere(), &format!("WebRTC: {} (checking)", cfg.name))
            .await
            .ok_or_else(|| Refused(404, format!("no stream {}", cfg.stream)))?;
        let info = sub
            .wait_info(Duration::from_secs(12))
            .await
            .ok_or_else(|| Refused(504, format!("the conversion of {} did not start: {}", cfg.stream, sub.stream.snapshot().last_error.unwrap_or_default())))?;
        Ok((sub.stream.name.clone(), info))
    }

    /// What the stream carries; asks the source when it was never seen.
    async fn stream_info(&self, cfg: &ClientConfig) -> Result<Arc<StreamInfo>, Refused> {
        let state = self.hub.get(&cfg.stream).ok_or_else(|| Refused(404, format!("no stream {}", cfg.stream)))?;
        if let Some(i) = state.info_now() {
            return Ok(i);
        }
        let mut sub = self
            .hub
            .subscribe(&cfg.stream, nowhere(), &format!("WebRTC: {} (checking)", cfg.name))
            .ok_or_else(|| Refused(404, format!("no stream {}", cfg.stream)))?;
        sub.wait_info(Duration::from_secs(7))
            .await
            .ok_or_else(|| Refused(504, format!("{} did not answer", cfg.stream)))
    }
}

fn nowhere() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], 0))
}

/// The local address the viewer's packets will arrive on: the one the
/// kernel would send from towards it. `UMFULA_WEBRTC_IP` overrides it
/// (for a bridged container, give the host's LAN address).
fn local_ip_towards(peer: IpAddr) -> std::io::Result<IpAddr> {
    if let Some(ip) = std::env::var("UMFULA_WEBRTC_IP").ok().and_then(|s| s.parse().ok()) {
        return Ok(ip);
    }
    kernel_ip_towards(peer)
}

/// The local address the kernel would send from towards `peer`, whatever `UMFULA_WEBRTC_IP` says (for sessions umfula
/// starts itself, where the other side learns the address from the first packet).
pub(crate) fn kernel_ip_towards(peer: IpAddr) -> std::io::Result<IpAddr> {
    let any: SocketAddr = if peer.is_ipv4() { ([0, 0, 0, 0], 0).into() } else { "[::]:0".parse().unwrap() };
    let s = std::net::UdpSocket::bind(any)?;
    s.connect(SocketAddr::new(peer, 9))?;
    Ok(s.local_addr()?.ip())
}

#[derive(Clone, Copy)]
enum AudioKind {
    Pcmu,
    Pcma,
    Opus,
}

/// Which source tracks go to the viewer.
struct Plan {
    video_index: usize,
    video: Track,
    /// Prepended to key frames that arrive without them.
    params: Vec<Vec<u8>>,
    audio: Option<(usize, AudioKind)>,
    /// The media sections the answer accepted.
    mids: Vec<(Mid, MediaKind)>,
}

impl Plan {
    fn of(info: &StreamInfo) -> Option<Self> {
        let (vi, v) = info
            .tracks
            .iter()
            .enumerate()
            .find(|(_, t)| t.is_video() && matches!(t.codec, Codec::H264 | Codec::H265))?;
        let audio = info.tracks.iter().enumerate().find_map(|(i, t)| {
            if t.is_video() || t.codec != Codec::Passthrough {
                return None;
            }
            let name = t.rtpmap.as_deref()?.split('/').next()?.to_ascii_lowercase();
            match (name.as_str(), t.clock_rate) {
                ("pcmu", 8000) => Some((i, AudioKind::Pcmu)),
                ("pcma", 8000) => Some((i, AudioKind::Pcma)),
                ("opus", 48000) => Some((i, AudioKind::Opus)),
                _ => None,
            }
        });
        Some(Self { video_index: vi, video: v.clone(), params: param_sets(v), audio, mids: Vec::new() })
    }
}

/// A frame as Annex-B, with the parameter sets in front of a key frame
/// that came without them.
fn annex_b(plan: &Plan, data: &[u8], key: bool) -> Vec<u8> {
    video::annex_b(plan.video.codec, &plan.params, data, key)
}

/// One viewer: drives the WebRTC state machine, and once connected sends the
/// stream to it.
async fn run(
    hub: &Hub,
    stream: &str,
    label: &str,
    mut rtc: Rtc,
    socket: UdpSocket,
    plan: Plan,
    from: IpAddr,
) -> anyhow::Result<()> {
    let local = socket.local_addr()?;
    let started = Instant::now();
    let mut buf = vec![0u8; 2000];
    let mut sub: Option<Subscription> = None;
    let mut video: Option<(Mid, str0m::format::PayloadParams)> = None;
    let mut audio: Option<(Mid, str0m::format::PayloadParams)> = None;
    let mut need_key = true;
    // The hub's cached frames since the last key frame, sent first so the
    // picture starts at once.
    let mut backlog: std::collections::VecDeque<Arc<Item>> = Default::default();
    // Key-frame requests: the first `replaying` items of the backlog are a
    // replay of frames the viewer had before, so they get new times.
    let mut replaying = 0usize;
    let mut replayed_at: Option<Instant> = None;
    let (mut vclock, mut aclock) = (Timeline::default(), Timeline::default());
    let afreq = if matches!(plan.audio, Some((_, AudioKind::Opus))) { 48_000 } else { 8_000 };

    loop {
        // Drain everything str0m wants done before the next input.
        let deadline = loop {
            match rtc.poll_output()? {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    let _ = socket.send_to(&t.contents, t.destination).await;
                }
                Output::Event(e) => match e {
                    Event::Connected => {
                        video = pick(&mut rtc, &plan.mids, MediaKind::Video, |c| {
                            c == if plan.video.codec == Codec::H265 { RtcCodec::H265 } else { RtcCodec::H264 }
                        });
                        audio = plan.audio.and_then(|_| {
                            pick(&mut rtc, &plan.mids, MediaKind::Audio, |c| matches!(c, RtcCodec::PCMU | RtcCodec::PCMA | RtcCodec::Opus))
                        });
                        sub = hub.subscribe(stream, SocketAddr::new(from, 0), label);
                        let Some(s) = sub.as_mut() else { anyhow::bail!("stream {stream} is gone") };
                        backlog = s.start_live().into();
                        need_key = true;
                        info!(client = %label, viewer = %from, video = video.is_some(), audio = audio.is_some(), media = plan.mids.len(), "WebRTC viewer connected");
                    }
                    Event::KeyframeRequest(KeyframeRequest { mid, kind, .. }) => {
                        let ours = video.as_ref().is_some_and(|(m, _)| *m == mid);
                        let due = replayed_at.is_none_or(|at| at.elapsed() >= REPLAY_EVERY);
                        if let (true, true, 0, Some(s)) = (ours, due, replaying, sub.as_mut()) {
                            // Everything since the last key frame again, from a fresh
                            // queue position so nothing is sent twice from the queue.
                            let mut again: std::collections::VecDeque<Arc<Item>> = s.start_live_full().into();
                            again.retain(|i| matches!(&**i, Item::Frame { track, .. } if *track == plan.video_index));
                            replaying = again.len();
                            need_key = true;
                            backlog = again;
                            replayed_at = Some(Instant::now());
                            s.client.key_requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            debug!(client = %label, viewer = %from, ?kind, frames = replaying, "key frame asked for: replaying since the last key frame");
                        }
                    }
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => return Ok(()),
                    _ => {}
                },
            }
        };
        if !rtc.is_alive() {
            return Ok(());
        }
        if sub.is_none() && started.elapsed() > CONNECT_LIMIT {
            anyhow::bail!("viewer did not connect within {CONNECT_LIMIT:?}");
        }
        let next = async {
            if let Some(item) = backlog.pop_front() {
                let again = replaying > 0;
                replaying = replaying.saturating_sub(1);
                return Some(Ok((item, again)));
            }
            match sub.as_mut() {
                Some(s) => Some(s.rx.recv().await.map(|i| (i, false))),
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            r = socket.recv_from(&mut buf) => {
                let (n, source) = r?;
                let Ok(contents) = buf[..n].try_into() else { continue };
                rtc.handle_input(Input::Receive(
                    Instant::now(),
                    Receive { proto: Protocol::Udp, source, destination: local, contents },
                ))?;
            }
            _ = tokio::time::sleep_until(deadline.into()) => {
                rtc.handle_input(Input::Timeout(Instant::now()))?;
            }
            item = next => match item {
                Some(Ok((item, again))) => {
                    let Item::Frame { track, timestamp, key, data } = &*item else { continue };
                    if *track == plan.video_index {
                        if need_key && !key {
                            continue;
                        }
                        need_key = false;
                        let Some((mid, pt)) = &video else { continue };
                        let frame = annex_b(&plan, data, *key);
                        // A replayed frame is older than what the viewer has: it
                        // gets the next tick, and later frames move on with it.
                        let t = if again {
                            vclock.skip(1);
                            vclock.now()
                        } else {
                            vclock.map(*timestamp)
                        };
                        let wall = vclock.wall(t, 90_000);
                        if let Some(w) = rtc.writer(*mid) {
                            w.write(pt.pt(), wall, MediaTime::new(t, Frequency::NINETY_KHZ), frame.as_slice())?;
                        }
                        if let Some(s) = &sub {
                            use std::sync::atomic::Ordering::Relaxed;
                            s.client.frames.fetch_add(1, Relaxed);
                            s.client.bytes.fetch_add(frame.len() as u64, Relaxed);
                            s.client.playing.store(true, Relaxed);
                        }
                    } else if plan.audio.map(|(i, _)| i) == Some(*track) && !need_key {
                        let Some((mid, pt)) = &audio else { continue };
                        let t = aclock.map(*timestamp);
                        let freq = Frequency::new(afreq).expect("non-zero");
                        if let Some(w) = rtc.writer(*mid) {
                            let wall = aclock.wall(t, afreq as u64);
                            w.write(pt.pt(), wall, MediaTime::new(t, freq), &data[..])?;
                        }
                        if let Some(s) = &sub {
                            s.client.bytes.fetch_add(data.len() as u64, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
                Some(Err(RecvError::Lagged(n))) => {
                    if let Some(s) = &sub {
                        s.client.dropped.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                    }
                    need_key = true;
                }
                Some(Err(RecvError::Closed)) | None => anyhow::bail!("stream ended"),
            },
        }
    }
}

/// The media sections of an SDP answer that are not refused (port 0).
/// str0m reports no MediaAdded for media it accepts from an offer.
fn answer_mids(sdp: &str) -> Vec<(Mid, MediaKind)> {
    let mut out = Vec::new();
    let mut kind = None;
    for line in sdp.lines() {
        if let Some(m) = line.strip_prefix("m=") {
            let mut f = m.split_whitespace();
            let (k, port) = (f.next(), f.next());
            kind = match (k, port) {
                (_, Some("0")) => None,
                (Some("video"), _) => Some(MediaKind::Video),
                (Some("audio"), _) => Some(MediaKind::Audio),
                _ => None,
            };
        } else if let (Some(mid), Some(k)) = (line.strip_prefix("a=mid:"), kind) {
            out.push((Mid::from(mid.trim()), k));
        }
    }
    out
}

/// The first negotiated media of `kind` and its payload type for a codec.
fn pick(
    rtc: &mut Rtc,
    mids: &[(Mid, MediaKind)],
    kind: MediaKind,
    want: impl Fn(RtcCodec) -> bool,
) -> Option<(Mid, str0m::format::PayloadParams)> {
    for (mid, k) in mids {
        if *k != kind {
            continue;
        }
        let Some(w) = rtc.writer(*mid) else { continue };
        let params = w.payload_params().find(|p| want(p.spec().codec)).cloned();
        if let Some(p) = params {
            return Some((*mid, p));
        }
    }
    None
}

/// The play page: a WHEP player for one client.
pub fn play_page(id: &str, name: &str) -> String {
    PLAY_PAGE.replace("{{ID}}", &esc(id)).replace("{{NAME}}", &esc(name))
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

const PLAY_PAGE: &str = include_str!("../../assets/play.html");

#[cfg(test)]
mod tests {
    use super::*;

    fn track(media: &str, codec: Codec, rtpmap: &str, rate: u32, fmtp: Option<&str>) -> Track {
        Track {
            media: media.into(),
            codec,
            payload_type: 96,
            clock_rate: rate,
            rtpmap: Some(rtpmap.into()),
            fmtp: fmtp.map(Into::into),
        }
    }

    #[test]
    fn plan_picks_video_and_passable_audio() {
        let info = StreamInfo {
            tracks: vec![
                track("audio", Codec::Aac, "MPEG4-GENERIC/16000", 16000, None),
                track("video", Codec::H264, "H264/90000", 90000, Some("packetization-mode=1;sprop-parameter-sets=Z0IAKeKQFAe2AtwEBAaQeJEV,aM48gA==")),
                track("audio", Codec::Passthrough, "PCMA/8000", 8000, None),
            ],
        };
        let p = Plan::of(&info).unwrap();
        assert_eq!(p.video_index, 1);
        assert!(matches!(p.audio, Some((2, AudioKind::Pcma))));
        assert_eq!(p.params.len(), 2);
        assert_eq!(p.params[0][0] & 0x1f, 7);
        // AAC alone is not passed.
        let aac = StreamInfo { tracks: vec![info.tracks[1].clone(), info.tracks[0].clone()] };
        assert!(Plan::of(&aac).unwrap().audio.is_none());
    }

    #[test]
    fn key_frame_gets_parameter_sets_once() {
        let info = StreamInfo {
            tracks: vec![track("video", Codec::H264, "H264/90000", 90000, Some("sprop-parameter-sets=Z0IAKeKQFAe2AtwEBAaQeJEV,aM48gA=="))],
        };
        let p = Plan::of(&info).unwrap();
        // Hub frames are length-prefixed NAL units.
        let idr = [0, 0, 0, 3, 0x65, 0x88, 0x84];
        let out = annex_b(&p, &idr, true);
        assert_eq!(out.windows(4).filter(|w| *w == [0, 0, 0, 1]).count(), 3);
        assert_eq!(&out[out.len() - 7..], &[0, 0, 0, 1, 0x65, 0x88, 0x84]);
        // A key frame that has its own SPS is left alone.
        let mut own = Vec::new();
        for nal in [&p.params[0][..], &p.params[1][..], &[0x65, 0x88][..]] {
            own.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            own.extend_from_slice(nal);
        }
        assert_eq!(annex_b(&p, &own, true).windows(4).filter(|w| *w == [0, 0, 0, 1]).count(), 3);
        // Not a key frame: nothing added.
        assert_eq!(annex_b(&p, &[0, 0, 0, 2, 0x41, 1], false), vec![0, 0, 0, 1, 0x41, 1]);
    }

    #[test]
    fn mids_from_answer() {
        let sdp = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 99\r\na=mid:0\r\nm=audio 0 UDP/TLS/RTP/SAVPF 96\r\na=mid:1\r\nm=audio 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:a2\r\n";
        let m = answer_mids(sdp);
        assert_eq!(m.len(), 2);
        assert_eq!((m[0].0, m[0].1), (Mid::from("0"), MediaKind::Video));
        assert_eq!((m[1].0, m[1].1), (Mid::from("a2"), MediaKind::Audio));
    }

    #[test]
    fn mangled_answer_never_panics() {
        let mut m = crate::mangle::Mangler::new(0x5d9);
        let sdp = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 99\r\na=mid:0\r\nm=audio 0 UDP/TLS/RTP/SAVPF 96\r\na=mid:1\r\n";
        for _ in 0..20_000 {
            let _ = answer_mids(&m.text(sdp));
        }
    }
}
