/*
 *
 *    Copyright (c) 2026 Project CHIP Authors
 *
 *    Licensed under the Apache License, Version 2.0 (the "License");
 *    you may not use this file except in compliance with the License.
 *    You may obtain a copy of the License at
 *
 *        http://www.apache.org/licenses/LICENSE-2.0
 *
 *    Unless required by applicable law or agreed to in writing, software
 *    distributed under the License is distributed on an "AS IS" BASIS,
 *    WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 *    See the License for the specific language governing permissions and
 *    limitations under the License.
 */

//! umfula's Matter camera (one process per Matter client umfula serves).
//!
//! Started from rs-matter's `webrtc_camera` example (Apache-2.0). The picture, sound and snapshots come from umfula over
//! its media socket (`media.rs`); WebRTC is str0m. Clusters on endpoint 1: Camera AV Stream Management (video, audio,
//! snapshots), WebRTC Transport Provider, Push AV Stream Transport (recordings, `recording.rs`) and Zone Management
//! (motion zones, `zones.rs`).
//!
//! All on one thread: `matter.run`, mDNS, the responder and the interaction model are joined in one `select` with
//! `drive`, a `LocalExecutor` that runs one `session_loop` per WebRTC session. The `WebRtcHooks` methods run on the
//! Matter command-dispatch task; they only touch a shared `RefCell` and post on `async_channel` queues, and never
//! hold a borrow across an `.await`.

use core::cell::RefCell;
use core::pin::pin;

use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::rc::Rc;
use std::time::{Duration, Instant};

use async_channel::{Receiver, Sender};
use async_executor::LocalExecutor;
use async_io::Async;

use log::{info, warn};

use rand::Rng;

use rs_matter::crypto::{default_crypto, Crypto};
use rs_matter::dm::clusters::app::cam_av_stream::{
    CamAvError, CameraAvStreamConfig, CameraAvStreamHandler, CameraAvStreamHooks,
    RateDistortionPoint, StreamUsageEnum, VideoCodecEnum, VideoSensorParams, VideoStream,
};
use rs_matter::dm::clusters::app::webrtc_prov::{
    AnswerOutcome, HandlerAsyncAdaptor as WebRtcAdaptor, IceCandidateSink, OfferParams,
    OutboundWork, SolicitOutcome, WebRtcError, WebRtcHooks, WebRtcProvHandler,
};
use rs_matter::dm::clusters::basic_info::BasicInfoConfig;
use rs_matter::dm::clusters::decl::globals::{ICECandidateStruct, WebRTCEndReasonEnum};
use rs_matter::dm::clusters::desc::{self, ClusterHandler as _};
use rs_matter::dm::clusters::groups::{self, ClusterHandler as _};
use rs_matter::dm::devices::test::{DAC_PRIVKEY, TEST_DEV_ATT, TEST_DEV_DET};
use rs_matter::dm::devices::DEV_TYPE_CAMERA;
use rs_matter::dm::endpoints;
// UnixNetifs on Linux/macOS, the if-addrs fallback on Windows.
use rs_matter::dm::networks::SysNetifs;
use rs_matter::dm::{DataModel, Dataver, Endpoint, Node};
use rs_matter::error::Error;
use rs_matter::im::{InteractionModel, InteractionModelState};
use rs_matter::pairing::qr::QrTextType;
use rs_matter::pairing::DiscoveryCapabilities;
use rs_matter::persist::DirKvBlobStore;
use rs_matter::respond::DefaultResponder;
use rs_matter::sc::pase::MAX_COMM_WINDOW_TIMEOUT_SECS;
use rs_matter::tlv::TLVArray;
use rs_matter::transport::MatterBuffers;
use rs_matter::utils::futures::{select, select4, Coalesce};
use rs_matter::utils::init::InitMaybeUninit;
use rs_matter::{clusters, devices, Matter};

use static_cell::StaticCell;

use str0m::change::SdpOffer;
use str0m::format::Codec;
use str0m::media::{MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};

// The generated TLV builder for an `ICECandidateStruct` array element.

mod media;
mod mdns;
mod recording;
mod tls;
mod zones;

// ---------------------------------------------------------------------------
// Handler sizing
// ---------------------------------------------------------------------------

const N_SESSIONS: usize = 4;
const SDP_LEN: usize = 8 * 1024;
// Must be large enough to hold an outbound `Answer(sdp)` invoke payload,
// i.e. the full SDP plus TLV framing overhead.
const OUT_LEN: usize = SDP_LEN + 1024;
// Bounds for the per-invoke ICE candidate snapshot — `WebRtcProvHandler`
// stack-allocates `Vec<String<CAND_LEN>, MAX_CAND>` for each
// outbound `IceCandidates` invoke and hands a `&mut` sink view to the
// hook. SDP candidate strings are typically <100 bytes; trickle rounds
// rarely exceed a handful of candidates.
const CAND_LEN: usize = 256;
const MAX_CAND: usize = 16;

type WebRtc =
    WebRtcProvHandler<'static, Str0mHooks, N_SESSIONS, SDP_LEN, OUT_LEN, CAND_LEN, MAX_CAND>;

/// Stream usages advertised by the `CameraAVStreamManagement` cluster, in
/// priority order (highest priority first). `LiveView` is the only usage
/// currently relevant to WebRTC signaling with SmartThings / Google Home.
const CAM_AV_STREAM_USAGES: &[StreamUsageEnum] = &[StreamUsageEnum::LiveView, StreamUsageEnum::Recording];

/// One advertised `RateDistortionTradeOffPoints` operating point: H.264
/// at 640x360 minimum, 500 kbps minimum bitrate. SmartThings inspects
/// this list before issuing a `VideoStreamAllocate`.
const CAM_AV_RATE_DISTORTION: &[RateDistortionPoint] = &[RateDistortionPoint {
    codec: VideoCodecEnum::H264,
    min_resolution: (640, 360),
    min_bit_rate: 500_000,
}];

/// Maximum number of allocated video streams: the one made at start and one the controller allocates.
const CAM_AV_NV: usize = 2;

/// Camera AV Stream Management hooks. Video goes out as the camera sends it (the WebRTC session starts and stops
/// it), so allocations are only remembered to pick the stream that fits; snapshots come from umfula.
struct Str0mCamHooks {
    media: Option<media::Media>,
}

impl CameraAvStreamHooks for Str0mCamHooks {
    async fn allocate_video(&self, stream: &VideoStream) -> Result<(), CamAvError> {
        info!(
            "cam-av: allocate video #{} {:?} {}x{}@{}fps, {}-{} bit/s",
            stream.video_stream_id, stream.stream_usage, stream.max_width, stream.max_height, stream.max_frame_rate, stream.min_bit_rate, stream.max_bit_rate
        );
        // Remembered per use, to shape the stream when the view or a recording starts.
        let ask = media::Ask { width: stream.max_width, height: stream.max_height, kbps: stream.max_bit_rate / 1000 };
        let slot = if stream.stream_usage == StreamUsageEnum::Recording { &media::REC_ASK } else { &media::LIVE_ASK };
        *slot.lock().unwrap() = Some(ask);
        Ok(())
    }

    async fn modify_video(
        &self,
        id: u16,
        watermark: Option<bool>,
        osd: Option<bool>,
    ) -> Result<(), CamAvError> {
        info!(
            "cam-av: modify video #{} watermark={:?} osd={:?}",
            id, watermark, osd
        );
        Ok(())
    }

    async fn deallocate_video(&self, id: u16) -> Result<(), CamAvError> {
        info!("cam-av: deallocate video #{}", id);
        Ok(())
    }

    fn capture_snapshot(&self, width: u16, _height: u16) -> impl core::future::Future<Output = Result<Vec<u8>, CamAvError>> {
        let media = self.media.clone();
        async move {
            let Some(media) = media else { return Err(CamAvError::Failure) };
            // A Matter response carries at most about 64 KB: lower the quality until it fits.
            let fit = move || -> std::io::Result<Vec<u8>> {
                let mut last = Vec::new();
                for quality in [70u8, 55, 40, 25] {
                    last = media.snapshot(width, quality)?;
                    if last.len() <= 62_000 {
                        return Ok(last);
                    }
                }
                Err(std::io::Error::other(format!("{} bytes even at the lowest quality", last.len())))
            };
            match blocking::unblock(fit).await {
                Ok(jpeg) => {
                    info!("umfula-matter: snapshot {width} wide, {} bytes", jpeg.len());
                    Ok(jpeg)
                }
                Err(e) => {
                    warn!("umfula-matter: snapshot failed: {e}");
                    Err(CamAvError::Failure)
                }
            }
        }
    }

    fn speaker_changed(&self, muted: bool, volume: u8) {
        // The camera's own speaker volume stays as set on the camera; muting drops talk audio here.
        info!("umfula-matter: speaker muted={muted} volume={volume}");
        media::SPEAKER_MUTED.store(muted, std::sync::atomic::Ordering::Relaxed);
    }

    fn privacy_changed(&self, recording: bool, livestream: bool) {
        info!("umfula-matter: privacy: recording {recording}, live view {livestream}");
        media::PRIVATE_RECORDING.store(recording, std::sync::atomic::Ordering::Relaxed);
        media::PRIVATE_LIVESTREAM.store(livestream, std::sync::atomic::Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// Shared state between hooks (Matter-side) and driver (str0m-side)
// ---------------------------------------------------------------------------

/// A new session handed from `on_offer` over to the driver task.
struct NewSession {
    id: u16,
    rtc: Rtc,
    socket: Async<UdpSocket>,
    local_addr: SocketAddr,
    remote_cand_rx: Receiver<Candidate>,
    shutdown_rx: Receiver<()>,
    trickle_buf: Rc<RefCell<Vec<String>>>,
    outbound_tx: Sender<OutboundWork>,
    media: Option<media::Media>,
}

/// Hook-side handle to a live session.
struct SessionCtrl {
    remote_cand_tx: Sender<Candidate>,
    shutdown_tx: Sender<()>,
    /// Locally-gathered candidates awaiting transmission via
    /// `take_ice_candidates`. Populated by the driver, drained by the
    /// hook on each outbound `IceCandidates` invoke.
    trickle_buf: Rc<RefCell<Vec<String>>>,
    /// SDP Answer produced by `on_offer`, awaiting transmission via
    /// `take_answer_sdp`. `None` once the Answer has been pushed.
    answer_sdp: RefCell<Option<String>>,
}

struct Str0mInner {
    sessions: AllocMap<u16, SessionCtrl>,
}

/// Lives in a `StaticCell`; both the hooks (embedded in `WebRtcProvHandler`)
/// and the driver future hold a `&'static` borrow.
struct Str0mShared {
    inner: RefCell<Str0mInner>,
    new_session_tx: Sender<NewSession>,
    new_session_rx: Receiver<NewSession>,
    outbound_tx: Sender<OutboundWork>,
    outbound_rx: Receiver<OutboundWork>,
    media: Option<media::Media>,
}

impl Str0mShared {
    fn new(media: Option<media::Media>) -> Self {
        let (new_session_tx, new_session_rx) = async_channel::unbounded();
        let (outbound_tx, outbound_rx) = async_channel::unbounded();
        Self {
            inner: RefCell::new(Str0mInner {
                sessions: AllocMap::new(),
            }),
            new_session_tx,
            new_session_rx,
            outbound_tx,
            outbound_rx,
            media,
        }
    }

    /// Main async driver future. Joined into the top-level `select` and
    /// runs a `LocalExecutor` that owns one task per active session.
    async fn drive(&'static self) -> Result<(), Error> {
        let ex: LocalExecutor<'static> = LocalExecutor::new();
        let accept = async {
            while let Ok(new) = self.new_session_rx.recv().await {
                let sid = new.id;
                info!("umfula-matter: spawning session driver for {sid}");
                ex.spawn(session_loop(new)).detach();
            }
        };
        ex.run(accept).await;
        Ok(())
    }
}

/// The `WebRtcHooks` implementation; just a thin borrow of the shared state.
#[derive(Copy, Clone)]
struct Str0mHooks {
    shared: &'static Str0mShared,
}

// ---------------------------------------------------------------------------
// Minimal alloc-backed map (keeps us off `std::collections::HashMap`)
// ---------------------------------------------------------------------------

struct AllocMap<K, V> {
    entries: Vec<(K, V)>,
}

impl<K: Eq, V> AllocMap<K, V> {
    const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    fn insert(&mut self, k: K, v: V) {
        self.entries.retain(|e| e.0 != k);
        self.entries.push((k, v));
    }

    fn remove(&mut self, k: &K) -> Option<V> {
        let pos = self.entries.iter().position(|e| &e.0 == k)?;
        Some(self.entries.swap_remove(pos).1)
    }

    fn get(&self, k: &K) -> Option<&V> {
        self.entries.iter().find(|e| &e.0 == k).map(|e| &e.1)
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

// ---------------------------------------------------------------------------
// Per-session driver task
// ---------------------------------------------------------------------------

/// Drive a single `Rtc` + its UDP socket to completion. Owns the `Rtc`,
/// the `Async<UdpSocket>`, and the control receivers. Runs until
/// `IceConnectionState::Disconnected` is observed, a shutdown is signalled
/// via `EndSession`, or a fatal I/O / str0m error occurs.
async fn session_loop(session: NewSession) {
    let NewSession {
        id,
        mut rtc,
        socket,
        local_addr,
        remote_cand_rx,
        shutdown_rx,
        trickle_buf: _trickle_buf,
        outbound_tx,
        media,
    } = session;
    // What the controller allocated: size and bitrate (made by umfula's converter).
    let media = media.map(|m| m.for_view());
    if let Some(m) = &media {
        info!("umfula-matter[{id}]: view from {} as {}", m.stream, m.spec.as_deref().unwrap_or("the camera sends it"));
    }
    // live frames, started once the video track is negotiated and connected.
    let mut live: Option<async_channel::Receiver<media::Frame>> = None;
    let mut live_t0: Option<i64> = None;
    let mut live_waiting_key = true;
    // sound, when the controller asked for it and the stream has it.
    let mut audio_mid: Option<Mid> = None;
    let mut audio_pt: Option<Pt> = None;
    let mut sound: Option<async_channel::Receiver<media::Frame>> = None;
    let mut sound_t0: Option<i64> = None;
    // Talk: the controller's voice (Opus on the audio track) to the camera's speaker, opened on the first packet.
    let mut talk: Option<async_channel::Sender<(i64, Vec<u8>)>> = None;
    let mut talk_failed = false;
    let talk_t0 = Instant::now();

    let mut buf = vec![0u8; 2048];
    let mut end_reason = WebRTCEndReasonEnum::ICEFailed;

    let mut video_mid: Option<Mid> = None;
    let mut video_pt: Option<Pt> = None;
    let mut connected = false;

    'outer: loop {
        // Non-blocking drain of control messages.
        while let Ok(c) = remote_cand_rx.try_recv() {
            log::debug!("umfula-matter[{id}]: remote candidate {c:?}");
            rtc.add_remote_candidate(c);
        }
        if shutdown_rx.try_recv().is_ok() {
            end_reason = WebRTCEndReasonEnum::UserHangup;
            break 'outer;
        }

        // Live frames, one write per pass: str0m wants poll_output between writes.
        if let (Some(m), true, Some(mid), Some(pt)) = (media.as_ref(), connected, video_mid, video_pt) {
            if live.is_none() {
                let (tx, rx) = async_channel::bounded(64);
                m.play(tx, false);
                live = Some(rx);
                info!("umfula-matter[{id}]: playing {}", m.stream);
            }
            // Sound, started together with the picture.
            if let (None, Some(_), Some(_)) = (sound.as_ref(), audio_mid, audio_pt) {
                let (tx, rx) = async_channel::bounded(64);
                m.play(tx, true);
                sound = Some(rx);
                info!("umfula-matter[{id}]: playing the sound of {}", m.stream);
            }
            let mut wrote = false;
            if let (Some(rx), Some(amid), Some(apt)) = (sound.as_ref(), audio_mid, audio_pt) {
                // One write per pass: sound first when both are waiting (it is small and steady).
                if let Ok(f) = rx.try_recv() {
                    let t0 = *sound_t0.get_or_insert(f.ts_us);
                    let samples = ((f.ts_us - t0).max(0) as u64) * 48 / 1000;
                    if let Some(writer) = rtc.writer(amid) {
                        if let Err(e) = writer.write(apt, Instant::now(), MediaTime::new(samples, str0m::media::Frequency::FORTY_EIGHT_KHZ), f.data) {
                            warn!("umfula-matter[{id}]: sound write failed: {e}");
                        }
                    }
                    wrote = true;
                }
            }
            if let (false, Some(rx)) = (wrote, live.as_ref()) {
                if let Ok(f) = rx.try_recv() {
                    if live_waiting_key && !f.key {
                        // Start at a key frame.
                    } else {
                        live_waiting_key = false;
                        let t0 = *live_t0.get_or_insert(f.ts_us);
                        let mtime = MediaTime::from_90khz(((f.ts_us - t0).max(0) as u64) * 9 / 100);
                        if let Some(writer) = rtc.writer(mid) {
                            if let Err(e) = writer.write(pt, Instant::now(), mtime, f.data) {
                                warn!("umfula-matter[{id}]: Writer::write failed: {e}");
                            }
                        }
                    }
                }
            }
        }

        let out = match rtc.poll_output() {
            Ok(o) => o,
            Err(e) => {
                warn!("umfula-matter[{id}]: poll_output failed: {e}");
                break 'outer;
            }
        };

        match out {
            Output::Transmit(t) => {
                let n = t.contents.len();
                let k = packet_kind(&t.contents);
                log::debug!(
                    "umfula-matter[{id}]: TX -> {} {} bytes ({k})",
                    t.destination,
                    n
                );
                if let Err(e) = socket.send_to(&t.contents, t.destination).await {
                    warn!("umfula-matter[{id}]: send_to {} failed: {e}", t.destination);
                }
            }
            Output::Timeout(at) => {
                let now = Instant::now();
                // Queued frames and sound are sent within 2 ms.
                let deadline = match live.as_ref() {
                    Some(rx) if !rx.is_empty() || sound.as_ref().is_some_and(|s| !s.is_empty()) => now,
                    Some(_) => at.min(now + Duration::from_millis(2)),
                    None => at,
                };
                if deadline <= now {
                    // If the str0m deadline is past, feed it a Timeout.
                    if at <= now {
                        if let Err(e) = rtc.handle_input(Input::Timeout(now)) {
                            warn!("umfula-matter[{id}]: handle_input(Timeout) failed: {e}");
                            break 'outer;
                        }
                    }
                    continue;
                }
                // Race: UDP recv | deadline timer | new remote candidate | shutdown.
                let ev =
                    race_next_event(&socket, &mut buf, deadline, &remote_cand_rx, &shutdown_rx)
                        .await;
                match ev {
                    DriverEvent::Recv(Ok((n, from))) => {
                        let k = packet_kind(&buf[..n]);
                        log::debug!("umfula-matter[{id}]: RX <- {from} {n} bytes ({k})");
                        match Receive::new(Protocol::Udp, from, local_addr, &buf[..n]) {
                            Ok(r) => {
                                if let Err(e) = rtc.handle_input(Input::Receive(Instant::now(), r))
                                {
                                    warn!("umfula-matter[{id}]: handle_input(Receive) failed: {e}");
                                }
                            }
                            Err(e) => {
                                // Non-WebRTC packet — ignore.
                                log::debug!("umfula-matter[{id}]: dropped non-webrtc packet ({e})");
                            }
                        }
                    }
                    DriverEvent::Recv(Err(e)) => {
                        warn!("umfula-matter[{id}]: recv_from failed: {e}");
                        break 'outer;
                    }
                    DriverEvent::Timeout => {
                        // str0m's deadline or the 2 ms media check: feed str0m only when its time is up.
                        let now = Instant::now();
                        if at <= now {
                            if let Err(e) = rtc.handle_input(Input::Timeout(now)) {
                                warn!("umfula-matter[{id}]: handle_input(Timeout) failed: {e}");
                                break 'outer;
                            }
                        }
                    }
                    DriverEvent::NewRemote(c) => {
                        log::debug!("umfula-matter[{id}]: remote candidate {c:?}");
                        rtc.add_remote_candidate(c);
                    }
                    DriverEvent::Shutdown => {
                        end_reason = WebRTCEndReasonEnum::UserHangup;
                        break 'outer;
                    }
                }
            }
            Output::Event(ev) => match ev {
                Event::Connected => {
                    info!("umfula-matter[{id}]: ICE+DTLS connected");
                    connected = true;
                }
                Event::IceConnectionStateChange(s) => {
                    info!("umfula-matter[{id}]: ICE state -> {s:?}");
                    if matches!(s, IceConnectionState::Disconnected) {
                        end_reason = WebRTCEndReasonEnum::ICEFailed;
                        break 'outer;
                    }
                }
                Event::MediaAdded(m) => {
                    info!(
                        "umfula-matter[{id}]: MediaAdded mid={:?} kind={:?} dir={:?}",
                        m.mid, m.kind, m.direction
                    );
                    if media.is_some() && m.kind == MediaKind::Audio && audio_mid.is_none() {
                        if let Some(writer) = rtc.writer(m.mid) {
                            audio_pt = writer.payload_params().find(|p| p.spec().codec == Codec::Opus).map(|p| p.pt());
                            if audio_pt.is_some() {
                                audio_mid = Some(m.mid);
                                info!("umfula-matter[{id}]: Opus PT={audio_pt:?} bound to mid {:?}", m.mid);
                            }
                        }
                    }
                    if media.is_some() && m.kind == MediaKind::Video && video_mid.is_none() {
                        video_mid = Some(m.mid);
                        // Resolve an H.264 payload type for this mid. umfula: the cameras send High
                        // profile, so prefer that (then any with packetization mode 1, then any).
                        if let Some(writer) = rtc.writer(m.mid) {
                            let h264: Vec<_> = writer.payload_params().filter(|p| p.spec().codec == Codec::H264).collect();
                            let rank = |p: &&str0m::format::PayloadParams| {
                                let f = &p.spec().format;
                                let high = f.profile_level_id.is_some_and(|id| id >> 16 == 0x64);
                                let mode1 = f.packetization_mode == Some(1);
                                (high && mode1) as u8 * 2 + mode1 as u8
                            };
                            let pt = h264.iter().max_by_key(|p| rank(p)).map(|p| p.pt());
                            if let Some(pt) = pt {
                                info!(
                                    "umfula-matter[{id}]: H264 PT={pt:?} bound to mid {:?}",
                                    m.mid
                                );
                                video_pt = Some(pt);
                            } else {
                                warn!(
                                    "umfula-matter[{id}]: no H264 payload type negotiated for mid {:?}",
                                    m.mid
                                );
                            }
                        }
                    }
                }
                Event::MediaData(d) if d.params.spec().codec == Codec::Opus && !talk_failed => {
                    if media::SPEAKER_MUTED.load(std::sync::atomic::Ordering::Relaxed) {
                        continue;
                    }
                    let Some(m) = media.as_ref() else { continue };
                    let tx = talk.get_or_insert_with(|| {
                        let (tx, rx) = async_channel::bounded(100);
                        m.talk(rx);
                        info!("umfula-matter[{id}]: the controller talks ({:?})", d.params.spec().codec);
                        tx
                    });
                    let ts_us = d.network_time.saturating_duration_since(talk_t0).as_micros() as i64;
                    match tx.try_send((ts_us, d.data)) {
                        Ok(()) | Err(async_channel::TrySendError::Full(_)) => {}
                        Err(async_channel::TrySendError::Closed(_)) => {
                            // umfula could not reach the camera's speaker: stop trying for this session.
                            talk_failed = true;
                            talk = None;
                        }
                    }
                }
                other => {
                    log::debug!("umfula-matter[{id}]: str0m event {other:?}");
                }
            },
        }
    }

    // Notify the controller that we are tearing down.
    if let Err(e) = outbound_tx
        .send(OutboundWork::End {
            session_id: id,
            reason: end_reason,
        })
        .await
    {
        warn!("umfula-matter[{id}]: outbound End enqueue failed: {e}");
    }
    info!("umfula-matter[{id}]: session driver exited ({end_reason:?})");
}

enum DriverEvent {
    Recv(std::io::Result<(usize, SocketAddr)>),
    Timeout,
    NewRemote(Candidate),
    Shutdown,
}

/// Classify a UDP payload for logging:
/// - STUN/TURN: first byte 0x00..=0x03 (RFC 5389); also decode STUN message class.
/// - DTLS: first byte 20..=63 (RFC 5764)
/// - RTP/RTCP: first byte 128..=191 (RFC 5764)
fn packet_kind(b: &[u8]) -> String {
    match b.first().copied() {
        Some(0x00..=0x03) => {
            // STUN message-type is first 2 bytes, method in low 12 bits,
            // class in bits 4 & 8 of that 16-bit value.
            if b.len() < 2 {
                return "STUN(short)".into();
            }
            let mt = u16::from_be_bytes([b[0], b[1]]);
            let method = mt & 0x0FFF;
            let class = ((mt >> 4) & 1) | ((mt >> 7) & 2);
            let class_str = match class {
                0 => "Request",
                1 => "Indication",
                2 => "Success",
                3 => "Error",
                _ => "?",
            };
            let method_str = match method {
                0x001 => "Binding",
                0x003 => "Allocate",
                0x004 => "Refresh",
                0x006 => "Send",
                0x007 => "Data",
                0x008 => "CreatePermission",
                0x009 => "ChannelBind",
                _ => "Unknown",
            };
            format!("STUN {method_str}/{class_str}")
        }
        Some(20..=63) => "DTLS".into(),
        Some(128..=191) => "RTP/RTCP".into(),
        _ => "other".into(),
    }
}

async fn race_next_event(
    socket: &Async<UdpSocket>,
    buf: &mut [u8],
    deadline: Instant,
    remote_cand_rx: &Receiver<Candidate>,
    shutdown_rx: &Receiver<()>,
) -> DriverEvent {
    use futures_lite::future::or;

    let recv_fut = async { DriverEvent::Recv(socket.recv_from(buf).await) };
    let timer_fut = async {
        async_io::Timer::at(deadline).await;
        DriverEvent::Timeout
    };
    let remote_fut = async {
        match remote_cand_rx.recv().await {
            Ok(c) => DriverEvent::NewRemote(c),
            Err(_) => DriverEvent::Shutdown,
        }
    };
    let shutdown_fut = async {
        let _ = shutdown_rx.recv().await;
        DriverEvent::Shutdown
    };

    or(or(recv_fut, timer_fut), or(remote_fut, shutdown_fut)).await
}

// ---------------------------------------------------------------------------
// WebRtcHooks impl
// ---------------------------------------------------------------------------

impl WebRtcHooks for Str0mHooks {
    async fn on_solicit_offer(
        &self,
        session_id: u16,
        _params: &OfferParams,
    ) -> Result<SolicitOutcome, WebRtcError> {
        warn!(
            "umfula-matter: SolicitOffer (session {session_id}) rejected — \
             only controller offers are supported"
        );
        Err(WebRtcError::Failure)
    }

    async fn on_offer(
        &self,
        session_id: u16,
        sdp: &str,
        _params: &OfferParams,
    ) -> Result<AnswerOutcome, WebRtcError> {
        info!(
            "umfula-matter: ProvideOffer session {session_id}, offer len {} B",
            sdp.len()
        );

        if media::PRIVATE_LIVESTREAM.load(std::sync::atomic::Ordering::Relaxed) {
            info!("umfula-matter: live view refused: live view privacy is on");
            return Err(WebRtcError::InvalidInState);
        }
        let offer = SdpOffer::from_sdp_string(sdp).map_err(|e| {
            warn!("umfula-matter: SDP offer parse failed: {e}");
            WebRtcError::DynamicConstraint
        })?;

        let bind_addr: SocketAddr = ([0u8, 0, 0, 0], 0u16).into();
        let socket = Async::<UdpSocket>::bind(bind_addr).map_err(|e| {
            warn!("umfula-matter: udp bind failed: {e}");
            WebRtcError::Failure
        })?;
        let local_addr = socket.as_ref().local_addr().map_err(|e| {
            warn!("umfula-matter: local_addr failed: {e}");
            WebRtcError::Failure
        })?;

        // The socket is bound to 0.0.0.0 so it can receive from any interface,
        // but ICE requires a concrete routable IP in the host candidate. Probe
        // the kernel's routing table by UDP-connecting to a dummy public address
        // (TEST-NET-2, no packets actually sent) to discover the preferred
        // outbound IPv4.
        let host_ip = UdpSocket::bind(SocketAddr::from(([0u8, 0, 0, 0], 0u16)))
            .and_then(|s| {
                s.connect(SocketAddr::from(([198u8, 51, 100, 1], 80)))?;
                s.local_addr()
            })
            .ok()
            .map(|a| a.ip())
            .filter(|ip| !ip.is_unspecified())
            .ok_or_else(|| {
                warn!("umfula-matter: could not determine local routable IP");
                WebRtcError::Failure
            })?;
        let host_addr = SocketAddr::new(host_ip, local_addr.port());

        let mut rtc = Rtc::new(Instant::now());
        let cand = Candidate::host(host_addr, "udp").map_err(|e| {
            warn!("umfula-matter: Candidate::host failed: {e}");
            WebRtcError::Failure
        })?;
        let local_cand_sdp = cand.to_sdp_string();
        rtc.add_local_candidate(cand);

        let answer = rtc.sdp_api().accept_offer(offer).map_err(|e| {
            warn!("umfula-matter: accept_offer failed: {e}");
            WebRtcError::DynamicConstraint
        })?;
        let answer_sdp = answer.to_sdp_string();
        let dirs = |sdp: &str| {
            sdp.lines()
                .filter(|l| l.starts_with("m=") || matches!(l.trim(), "a=sendrecv" | "a=sendonly" | "a=recvonly" | "a=inactive"))
                .map(|l| l.split(' ').next().unwrap_or("").trim().to_string())
                .collect::<Vec<_>>()
                .join(" ")
        };
        info!("umfula-matter: session {session_id} offer [{}] answer [{}]", dirs(sdp), dirs(&answer_sdp));

        // Plumb the session over to the driver task.
        let (remote_cand_tx, remote_cand_rx) = async_channel::unbounded();
        let (shutdown_tx, shutdown_rx) = async_channel::bounded(1);
        let trickle_buf = Rc::new(RefCell::new(vec![local_cand_sdp]));

        {
            let mut inner = self.shared.inner.borrow_mut();
            inner.sessions.insert(
                session_id,
                SessionCtrl {
                    remote_cand_tx,
                    shutdown_tx,
                    trickle_buf: trickle_buf.clone(),
                    answer_sdp: RefCell::new(Some(answer_sdp)),
                },
            );
            info!(
                "umfula-matter: session {session_id} established, bind = {local_addr}, \
                 host candidate = {host_addr}, active sessions = {}",
                inner.sessions.len()
            );
        }

        // Send the session to the driver. If this fails, the driver task
        // is gone — bail.
        self.shared
            .new_session_tx
            .send(NewSession {
                id: session_id,
                rtc,
                socket,
                // Use the routable host address (not the 0.0.0.0 bind
                // address), because str0m's ICE agent matches incoming
                // packets' `destination` against the local candidate list,
                // which contains the host address.
                local_addr: host_addr,
                remote_cand_rx,
                shutdown_rx,
                trickle_buf,
                outbound_tx: self.shared.outbound_tx.clone(),
                media: self.shared.media.clone(),
            })
            .await
            .map_err(|e| {
                warn!("umfula-matter: new_session enqueue failed: {e}");
                WebRtcError::Failure
            })?;

        // Push the SDP Answer to the controller's WebRTCTransportRequestor.
        if let Err(e) = self
            .shared
            .outbound_tx
            .send(OutboundWork::Answer { session_id })
            .await
        {
            warn!("umfula-matter: outbound Answer enqueue failed: {e}");
        }

        // Request the outbound-trickle pump to flush our host candidate.
        if let Err(e) = self
            .shared
            .outbound_tx
            .send(OutboundWork::IceCandidates { session_id })
            .await
        {
            warn!("umfula-matter: outbound IceCandidates enqueue failed: {e}");
        }

        Ok(AnswerOutcome {
            video_stream_id: None,
            audio_stream_id: None,
        })
    }

    async fn on_answer(&self, session_id: u16, _sdp: &str) -> Result<(), WebRtcError> {
        warn!("umfula-matter: unexpected ProvideAnswer for session {session_id}");
        Err(WebRtcError::InvalidInState)
    }

    async fn on_ice_candidates(
        &self,
        session_id: u16,
        candidates: &TLVArray<'_, ICECandidateStruct<'_>>,
    ) -> Result<(), WebRtcError> {
        // Collect parsed candidates without holding the inner borrow.
        let mut parsed: Vec<Candidate> = Vec::new();
        for cand in candidates.iter() {
            let cand = match cand {
                Ok(c) => c,
                Err(e) => {
                    warn!("umfula-matter: malformed ICE candidate in batch: {e}");
                    continue;
                }
            };
            let sdp_line = match cand.candidate() {
                Ok(s) => s,
                Err(e) => {
                    warn!("umfula-matter: ICE candidate TLV missing SDP string: {e}");
                    continue;
                }
            };
            let trimmed = sdp_line.trim_start_matches("a=");
            match Candidate::from_sdp_string(trimmed) {
                Ok(c) => parsed.push(c),
                Err(e) => warn!("umfula-matter: Candidate::from_sdp_string failed: {e}"),
            }
        }

        let sender = {
            let inner = self.shared.inner.borrow();
            let Some(s) = inner.sessions.get(&session_id) else {
                warn!("umfula-matter: remote ICE for unknown session {session_id}");
                return Err(WebRtcError::InvalidInState);
            };
            s.remote_cand_tx.clone()
        };

        let added = parsed.len();
        for c in parsed {
            let _ = sender.send(c).await;
        }
        info!("umfula-matter: session {session_id} trickle-ICE +{added} remote candidates");
        Ok(())
    }

    async fn on_end_session(
        &self,
        session_id: u16,
        reason: WebRTCEndReasonEnum,
    ) -> Result<(), WebRtcError> {
        let ctrl = self.shared.inner.borrow_mut().sessions.remove(&session_id);
        if let Some(ctrl) = ctrl {
            let _ = ctrl.shutdown_tx.try_send(());
            info!(
                "umfula-matter: session {session_id} ended ({reason:?}), active = {}",
                self.shared.inner.borrow().sessions.len()
            );
        } else {
            warn!("umfula-matter: EndSession for unknown session {session_id}");
        }
        Ok(())
    }

    async fn next_outbound(&self) -> OutboundWork {
        // Park until the driver (or `on_offer`) posts something.
        // If the sender half ever dropped, await forever — no-op.
        match self.shared.outbound_rx.recv().await {
            Ok(w) => w,
            Err(_) => core::future::pending().await,
        }
    }

    async fn take_ice_candidates(
        &self,
        session_id: u16,
        out: &mut dyn IceCandidateSink,
    ) -> Result<(), WebRtcError> {
        // Snapshot-and-consume the trickle buffer. The handler will
        // iterate `out` inside a sync FnMut build closure that MRP
        // may re-run on retransmit — but the closure works off the
        // snapshot (not this queue), so re-runs are idempotent and
        // we can drain here without any in-flight bookkeeping.
        let inner = self.shared.inner.borrow();
        let Some(s) = inner.sessions.get(&session_id) else {
            return Ok(());
        };
        let drained: Vec<String> = s.trickle_buf.borrow_mut().drain(..).collect();
        for cand in &drained {
            out.push(cand)?;
        }
        Ok(())
    }

    async fn take_answer_sdp(
        &self,
        session_id: u16,
        sdp_out: &mut [u8],
    ) -> Result<usize, WebRtcError> {
        let sdp = {
            let inner = self.shared.inner.borrow();
            let Some(s) = inner.sessions.get(&session_id) else {
                warn!("umfula-matter: take_answer_sdp for unknown session {session_id}");
                return Err(WebRtcError::InvalidInState);
            };
            let taken = s.answer_sdp.borrow_mut().take();
            taken.ok_or_else(|| {
                warn!("umfula-matter: take_answer_sdp: no Answer queued for session {session_id}");
                WebRtcError::InvalidInState
            })?
        };
        if sdp.len() > sdp_out.len() {
            warn!(
                "umfula-matter: answer SDP ({} B) exceeds buffer ({} B)",
                sdp.len(),
                sdp_out.len()
            );
            return Err(WebRtcError::ResourceExhausted);
        }
        sdp_out[..sdp.len()].copy_from_slice(sdp.as_bytes());
        Ok(sdp.len())
    }
}

// ---------------------------------------------------------------------------
// Static state
// ---------------------------------------------------------------------------

static MATTER: StaticCell<Matter> = StaticCell::new();
// 6 large (1 MB) buffers: snapshots are large responses, and other exchanges (reports,
// WebRTC signalling) on the same TCP connection hold some at the same time.
static BUFFERS: StaticCell<MatterBuffers<9, 6>> = StaticCell::new();
static TCP_BUFFERS: StaticCell<rs_matter::transport::network::tcp::TcpNetworkBuffers> =
    StaticCell::new();
static STATE: StaticCell<InteractionModelState> = StaticCell::new();
static WEBRTC: StaticCell<WebRtc> = StaticCell::new();
static TLS_STORE: StaticCell<tls::TlsStore> = StaticCell::new();
static ZONE_HOOKS: StaticCell<zones::ZoneHooks> = StaticCell::new();
static ZONE_MGMT: StaticCell<zones::ZoneMgmt> = StaticCell::new();
static TLS_CERT: StaticCell<tls::TlsCertHandler> = StaticCell::new();
static TLS_CLIENT: StaticCell<tls::TlsClientHandler> = StaticCell::new();
/// At most this many push transports (recordings to a server) at once.
const PUSH_NC: usize = 4;
type PushAv = rs_matter::dm::clusters::app::push_av_stream::PushAvStreamHandler<'static, &'static recording::PushHooks, PUSH_NC>;
static PUSH_HOOKS: StaticCell<recording::PushHooks> = StaticCell::new();
static PUSH_AV: StaticCell<PushAv> = StaticCell::new();
const PUSH_FORMATS: &[rs_matter::dm::clusters::app::push_av_stream::SupportedFormat] = &[rs_matter::dm::clusters::app::push_av_stream::SupportedFormat {
    container_format: rs_matter::dm::clusters::app::push_av_stream::ContainerFormatEnum::CMAF,
    ingest_method: rs_matter::dm::clusters::app::push_av_stream::IngestMethodsEnum::CMAFIngest,
}];
static CAM_AV: StaticCell<CameraAvStreamHandler<'static, Str0mCamHooks, CAM_AV_NV, 2>> =
    StaticCell::new();
static SHARED: StaticCell<Str0mShared> = StaticCell::new();

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

fn main() -> Result<(), Error> {
    // rs-matter logs through `log` (bridged by tracing-subscriber), str0m through `tracing`; RUST_LOG overrides.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new("info,str0m=warn")
    });
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(true)
        .with_ansi(false)
        .init();

    let args = Args::parse();
    let basic: &'static BasicInfoConfig<'static> = Box::leak(Box::new(BasicInfoConfig {
        vendor_name: leak(&args.vendor),
        product_name: leak(&args.product),
        device_name: leak(&args.product),
        serial_no: leak(&args.serial),
        sw_ver_str: env!("CARGO_PKG_VERSION"),
        ..TEST_DEV_DET
    }));
    let passcode: &'static [u8; 4] = Box::leak(Box::new(args.passcode.to_le_bytes()));
    let comm = rs_matter::pairing::DevCommData::Passcode(rs_matter::pairing::BasicCommData {
        password: rs_matter::pairing::Spake2pVerifierPassword::new_from_ref(rs_matter::pairing::Spake2pVerifierPasswordRef::new(passcode)),
        discriminator: args.discriminator,
    });
    PORT.set(args.port).ok();
    let matter = MATTER.uninit().init_with(Matter::init(basic, comm, &TEST_DEV_ATT, args.port));

    std::fs::create_dir_all(&args.kvs).map_err(|_| rs_matter::error::ErrorCode::StdIoError)?;
    let store = DirKvBlobStore::new(args.kvs.clone());
    let media = media::Media::from_env();

    let buffers = BUFFERS.uninit().init_with(MatterBuffers::init());

    // Create the data model state (subscriptions, events).
    let state = STATE.init(InteractionModelState::new());

    // Bind the KV access object (the KV scratch buffer lives in `Matter`).
    let kv = matter.kv(store);

    // Re-hydrate the `Matter` instance (fabrics, basic info, RTC).
    matter.startup(&kv)?;

    let crypto = default_crypto(rand::rng(), DAC_PRIVKEY);
    let mut rand = crypto.rand()?;

    // the camera's real size, from the stream umfula serves.
    let (sensor_w, sensor_h) = media
        .as_ref()
        .and_then(|m| match m.info() {
            Ok(i) => {
                info!("umfula-matter: {} is {i}", m.stream);
                media::size(&i)
            }
            Err(e) => {
                warn!("umfula-matter: no description of {}: {e}", m.stream);
                None
            }
        })
        .unwrap_or((1920, 1080));
    MAIN_SIZE.set((sensor_w, sensor_h)).ok();
    let shared: &'static Str0mShared = SHARED.init(Str0mShared::new(media));
    let webrtc = WEBRTC.init(WebRtcProvHandler::new(
        Dataver::new_rand(&mut rand),
        matter,
        1,
        Str0mHooks { shared },
    ));
    let cam_av_config = CameraAvStreamConfig {
        max_concurrent_encoders: 1,
        max_encoded_pixel_rate: sensor_w as u32 * sensor_h as u32 * 30,
        sensor: VideoSensorParams {
            sensor_width: sensor_w,
            sensor_height: sensor_h,
            max_fps: 30,
            max_hdrfps: None,
        },
        min_viewport: (640, 360),
        max_content_buffer_size: 1_048_576,
        // Bits per second (MaxNetworkBandwidth). Controllers cap allocations at it: matter.js took the
        // old 10_000 (10 kbit/s) as the live view's maximum bitrate. umfula is on the wired LAN.
        max_network_bandwidth: 100_000_000,
        supported_stream_usages: CAM_AV_STREAM_USAGES,
        default_stream_usage_priorities: CAM_AV_STREAM_USAGES,
        rate_distortion_points: CAM_AV_RATE_DISTORTION,
        // the camera's sound, as Opus (umfula converts it), mono 48 kHz.
        mic_capabilities: Some(rs_matter::dm::clusters::app::cam_av_stream::AudioCapabilitiesConfig {
            max_channels: 1,
            supported_codecs: &[rs_matter::dm::clusters::app::cam_av_stream::AudioCodecEnum::OPUS],
            supported_sample_rates: &[48_000],
            supported_bit_depths: &[16],
        }),
        // Talk: the controller's Opus goes to the camera's speaker through its RTSP backchannel (umfula).
        // Half duplex: the cameras have no echo cancellation.
        speaker_capabilities: Some(rs_matter::dm::clusters::app::cam_av_stream::AudioCapabilitiesConfig {
            max_channels: 1,
            supported_codecs: &[rs_matter::dm::clusters::app::cam_av_stream::AudioCodecEnum::OPUS],
            supported_sample_rates: &[48_000],
            supported_bit_depths: &[16],
        }),
        two_way_talk: rs_matter::dm::clusters::app::cam_av_stream::TwoWayTalkSupportTypeEnum::HalfDuplex,
    };
    let cam_av: &'static CameraAvStreamHandler<'static, Str0mCamHooks, CAM_AV_NV, 2> = CAM_AV.init(CameraAvStreamHandler::new(
        Dataver::new_rand(&mut rand),
        1,
        cam_av_config,
        (rs_matter::dm::clusters::app::cam_av_stream::Feature::VIDEO | rs_matter::dm::clusters::app::cam_av_stream::Feature::AUDIO | rs_matter::dm::clusters::app::cam_av_stream::Feature::SPEAKER | rs_matter::dm::clusters::app::cam_av_stream::Feature::SNAPSHOT).bits(),
        Str0mCamHooks { media: shared.media.clone() },
    ));
    // No stream is allocated at start: controllers allocate what they use (VideoStreamAllocate).
    // TLS certificates and endpoints for push-AV uploads, kept next to the Matter state.
    let tls_store: &'static tls::TlsStore = TLS_STORE.init(tls::TlsStore::load(args.kvs.with_file_name("tls.json")));
    let tls_cert = TLS_CERT.init(tls::TlsCertHandler::new(Dataver::new_rand(&mut rand), tls_store));
    let tls_client = TLS_CLIENT.init(tls::TlsClientHandler::new(Dataver::new_rand(&mut rand), tls_store));
    // Motion zones (zones.rs), kept next to the Matter state.
    let zone_hooks: &'static zones::ZoneHooks = ZONE_HOOKS.init(zones::ZoneHooks::new(args.kvs.with_file_name("zones.json")));
    let zone_mgmt: &'static zones::ZoneMgmt = ZONE_MGMT.init(zones::ZoneMgmt::new(
        Dataver::new_rand(&mut rand),
        1,
        zones::config(sensor_w, sensor_h),
        zones::FEATURES,
        zone_hooks,
    ));
    zone_hooks.load(zone_mgmt);
    zones::TABLE.set(zone_hooks).ok();
    let zone_max = zones::config(sensor_w, sensor_h).two_d_cartesian_max;
    // Push AV: recordings uploaded to a controller's server (recording.rs).
    let (rec_tx, rec_rx) = async_channel::unbounded::<recording::RecEvent>();
    if let Some(pipe) = args.app_pipe.clone() {
        let tx = rec_tx.clone();
        zones::read_app_pipe(pipe, move |zone| {
            let _ = tx.try_send(recording::RecEvent::Zone(zone));
        });
    }
    let cam_av_ref: &'static CameraAvStreamHandler<'static, Str0mCamHooks, CAM_AV_NV, 2> = cam_av;
    let streams = recording::Streams {
        videos: Box::new(move || cam_av_ref.video_streams().iter().cloned().collect()),
        audios: Box::new(move || cam_av_ref.audio_streams().iter().cloned().collect()),
    };
    let push_hooks: &'static recording::PushHooks = PUSH_HOOKS.init(recording::PushHooks::new(
        tls_store,
        shared.media.clone(),
        streams,
        rec_tx,
        args.kvs.with_file_name("push"),
    ));
    let push_av: &'static PushAv = PUSH_AV.init(PushAv::new(
        Dataver::new_rand(&mut rand),
        1,
        rs_matter::dm::clusters::app::push_av_stream::PushAvStreamConfig { supported_formats: PUSH_FORMATS },
        push_hooks,
    ));
    let im = InteractionModel::new(
        matter,
        &crypto,
        buffers,
        data_model(matter, rand, webrtc, cam_av, tls_cert, tls_client, push_av, zone_mgmt),
        &kv,
        state,
    );

    // Bring the Data Model to its operational state: re-hydrate its persisted
    // state and deliver the `Startup` lifecycle op to all cluster handlers.
    futures_lite::future::block_on(im.startup())?;

    let responder = DefaultResponder::new(&im);
    let mut respond = pin!(responder.run::<4, 4>());
    let mut im_job = pin!(im.run());

    let udp_socket = Async::<UdpSocket>::bind(test_addr())?;

    // WebRTC ICE / STUN / DTLS messages routed over Matter can easily
    // exceed Matter's UDP MRU (~1200 B post-PASE); attach a TCP transport
    // and publish live TCP capability on `Transport` so the controller can
    // fall back to TCP for large payloads.
    let tcp_socket = Async::<TcpListener>::bind(test_addr())?;
    let tcp_buffers = TCP_BUFFERS
        .uninit()
        .init_with(rs_matter::transport::network::tcp::TcpNetworkBuffers::init());
    let tcp = rs_matter::transport::network::tcp::TcpNetwork::new(
        tcp_socket,
        tcp_buffers,
        &rs_matter::transport::network::tcp::TcpConfig::new(),
    )?;
    matter.transport().set_tcp_capability(
        rs_matter::transport::network::tcp::TcpCapability::ClientAndServer(
            rs_matter::transport::MAX_RX_BUF_SIZE as u32,
        ),
    );
    info!("TCP transport enabled, listening on {}", test_addr());

    let (mut net_send, mut net_recv, mut net_multicast) = {
        use rs_matter::transport::network::{Address, ChainedNetwork};

        let net_send = ChainedNetwork::new(|addr: &Address| addr.is_tcp(), &tcp, &udp_socket);
        let net_recv = ChainedNetwork::new(|addr: &Address| addr.is_tcp(), &tcp, &udp_socket);
        (net_send, net_recv, &udp_socket)
    };

    let mut mdns = pin!(mdns::run_mdns(matter, &crypto));
    let mut transport = pin!(rs_matter::utils::futures::select(
        matter.run(&crypto, &mut net_send, &mut net_recv, &mut net_multicast),
        tcp.run(),
    )
    .coalesce());
    let mut driver = pin!(shared.drive());

    if !matter.has_fabrics() {
        matter.print_standard_qr_text(DiscoveryCapabilities::IP)?;
        matter.print_standard_qr_code(QrTextType::Unicode, DiscoveryCapabilities::IP)?;
        matter.open_basic_comm_window(MAX_COMM_WINDOW_TIMEOUT_SECS, &crypto, &())?;
    }

    // Push AV: the recorders' Begin/End events, and Continuous pushes starting new sessions.
    let mut recordings = pin!(async {
        let mut zone_activity = zones::ZoneActivity::default();
        loop {
            let tick = async {
                async_io::Timer::after(Duration::from_secs(5)).await;
                None
            };
            match futures_lite::future::or(async { rec_rx.recv().await.ok() }, tick).await {
                Some(recording::RecEvent::Started { connection, trigger, session }) => {
                    if let Err(e) = push_av.transport_started(&im, connection, trigger, None, Some(session)) {
                        warn!("umfula-matter: PushTransportBegin: {e:?}");
                    }
                }
                Some(recording::RecEvent::Ended { connection, session }) => {
                    if let Err(e) = push_av.transport_stopped(&im, connection, Some(session)) {
                        warn!("umfula-matter: PushTransportEnd: {e:?}");
                    }
                }
                Some(recording::RecEvent::Motion { on, boxes }) => {
                    let now = Instant::now();
                    if on {
                        let hit = zones::hits(&boxes, &zone_hooks.zones(), zone_max);
                        let triggered = zone_hooks.triggered_zones();
                        for z in hit.iter().filter(|z| triggered.contains(z)) {
                            zone_mgmt.zone_activity(*z, rs_matter::dm::clusters::app::zone_mgmt::ZoneEventTriggeredReasonEnum::Motion);
                        }
                        zone_activity.hit(&hit, now);
                    } else {
                        zone_activity.clear();
                    }
                    push_hooks.motion(on, &zone_activity.active(now));
                }
                Some(recording::RecEvent::Zone(zone)) => {
                    if zone_hooks.triggered_zones().contains(&zone) {
                        zone_mgmt.zone_activity(zone, rs_matter::dm::clusters::app::zone_mgmt::ZoneEventTriggeredReasonEnum::Motion);
                    }
                    push_hooks.zone_motion(zone);
                }
                None => {
                    push_hooks.watch_zones(!zone_hooks.triggered_zones().is_empty());
                    push_hooks.tick();
                }
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), Error>(())
    });

    let matter_core = select4(&mut transport, &mut mdns, &mut respond, &mut im_job).coalesce();
    let all = select(matter_core, select(&mut driver, &mut recordings).coalesce()).coalesce();
    futures_lite::future::block_on(all)
}

// ---------------------------------------------------------------------------
// Node + handler wiring
// ---------------------------------------------------------------------------

/// Push AV Stream Transport with PerZoneSensitivity: each motion zone of a transport has its own sensitivity, as
/// the connectedhomeip camera app (and its certification tests) have it.
const PUSH_AV_CLUSTER: rs_matter::dm::Cluster<'static> =
    PushAv::CLUSTER.with_features(rs_matter::dm::clusters::decl::push_av_stream_transport::Feature::PER_ZONE_SENSITIVITY.bits());

const NODE: Node<'static> = Node {
    endpoints: &[
        // The root endpoint with the TLS clusters, which the spec puts on endpoint 0.
        Endpoint {
            id: endpoints::ROOT_ENDPOINT_ID,
            device_types: devices!(rs_matter::dm::devices::DEV_TYPE_ROOT_NODE),
            clusters: clusters!(eth; tls::TlsCertHandler::CLUSTER, tls::TlsClientHandler::CLUSTER),
            client_clusters: &[],
            unique_id: None,
            semantic_tags: &[],
        },
        Endpoint::new(
            1,
            devices!(DEV_TYPE_CAMERA),
            clusters!(
                desc::DescHandler::CLUSTER,
                groups::GroupsHandler::CLUSTER,
                CameraAvStreamHandler::<Str0mCamHooks, CAM_AV_NV, 2>::CLUSTER_VIDEO_AUDIO_SPEAKER_SNAPSHOT,
                WebRtc::CLUSTER,
                PUSH_AV_CLUSTER,
                zones::CLUSTER
            ),
        ),
    ],
};

#[allow(clippy::too_many_arguments)]
fn data_model<'a>(
    matter: &'a Matter<'a>,
    mut rand: impl Rng + Copy,
    webrtc: &'a WebRtc,
    cam_av: &'a CameraAvStreamHandler<'static, Str0mCamHooks, CAM_AV_NV, 2>,
    tls_cert: &'a tls::TlsCertHandler,
    tls_client: &'a tls::TlsClientHandler,
    push_av: &'static PushAv,
    zone_mgmt: &'a zones::ZoneMgmt,
) -> impl DataModel + 'a {
    (
        NODE,
        endpoints::EthSysHandlerBuilder::new()
            .netif_diag(&SysNetifs)
            .build(matter, rand)
            .chain(
                |e, c| e == 1 && c == desc::DescHandler::CLUSTER.id,
                rs_matter::dm::Async(desc::DescHandler::new(Dataver::new_rand(&mut rand)).adapt()),
            )
            .chain(
                |e, c| e == 1 && c == groups::GroupsHandler::CLUSTER.id,
                rs_matter::dm::Async(
                    groups::GroupsHandler::new(Dataver::new_rand(&mut rand), matter).adapt(),
                ),
            )
            .chain(
                |e, c| e == 1 && c == CameraAvStreamHandler::<Str0mCamHooks, CAM_AV_NV, 2>::CLUSTER.id,
                rs_matter::dm::clusters::app::cam_av_stream::HandlerAsyncAdaptor(cam_av),
            )
            .chain(
                |e, c| e == 1 && c == WebRtc::CLUSTER.id,
                WebRtcAdaptor(webrtc),
            )
            .chain(
                |e, c| e == 1 && c == PushAv::CLUSTER.id,
                zones::PushAvAdaptor(push_av),
            )
            .chain(
                |e, c| e == 1 && c == zones::ZoneMgmt::CLUSTER.id,
                rs_matter::dm::clusters::decl::zone_management::HandlerAsyncAdaptor(zone_mgmt),
            )
            .chain(
                |e, c| e == 0 && c == tls::TlsCertHandler::CLUSTER.id,
                rs_matter::dm::clusters::decl::tls_certificate_management::HandlerAsyncAdaptor(tls_cert),
            )
            .chain(
                |e, c| e == 0 && c == tls::TlsClientHandler::CLUSTER.id,
                rs_matter::dm::clusters::decl::tls_client_management::HandlerAsyncAdaptor(tls_client),
            ),
    )
}

/// The Matter port umfula gave (`--secured-device-port`).
static PORT: std::sync::OnceLock<u16> = std::sync::OnceLock::new();

/// The size of the camera's main stream.
static MAIN_SIZE: std::sync::OnceLock<(u16, u16)> = std::sync::OnceLock::new();

fn test_addr() -> SocketAddr {
    SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, *PORT.get().unwrap_or(&5540)))
}

fn leak(s: &str) -> &'static str {
    Box::leak(s.to_string().into_boxed_str())
}

/// The options umfula starts its Matter connector with (the ones chip-camera-app took).
struct Args {
    kvs: std::path::PathBuf,
    discriminator: u16,
    passcode: u32,
    port: u16,
    vendor: String,
    product: String,
    serial: String,
    /// The SDK certification tests' app pipe (zones.rs; umfula never gives it).
    app_pipe: Option<std::path::PathBuf>,
}

impl Args {
    fn parse() -> Self {
        let mut a = Args {
            kvs: std::env::temp_dir().join("umfula-matter"),
            discriminator: 3840,
            passcode: 20202021,
            port: 5540,
            vendor: "umfula".into(),
            product: "umfula camera".into(),
            serial: "1".into(),
            app_pipe: None,
        };
        let mut it = std::env::args().skip(1);
        while let Some(k) = it.next() {
            let mut v = || it.next().unwrap_or_default();
            match k.as_str() {
                // chip-camera-app took a KVS file; this one keeps a folder next to it.
                "--KVS" => a.kvs = std::path::PathBuf::from(format!("{}.d", v())),
                "--discriminator" => a.discriminator = v().parse().unwrap_or(a.discriminator),
                "--passcode" => a.passcode = v().parse().unwrap_or(a.passcode),
                "--secured-device-port" => a.port = v().parse().unwrap_or(a.port),
                "--vendor-name" => a.vendor = v(),
                "--product-name" => a.product = v(),
                "--serial-number" => a.serial = v(),
                "--app-pipe" => a.app_pipe = Some(v().into()),
                _ => {
                    let _ = v();
                }
            }
        }
        a
    }
}
