//! One HomeKit live view: frames of an umfula stream, sent to the controller
//! as SRTP.
//!
//! It runs only between Start and End. The stream is subscribed through the
//! hub like any client, so a live view shows on the status page and a stream
//! that needs converting (HomeKit takes H.264) is read converted.
//!
//! The controller's bitrate is the view's ask on its subscription
//! (`want_kbps`): an adaptive conversion encodes at it. A Reconfigure with a
//! new bitrate only changes that ask; one with a new size moves the view to
//! another stream, at that stream's next key frame, with the RTP clock
//! running on (the old stream is sent until then).

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use tokio::net::UdpSocket;
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, info};

use super::srtp::{self, Srtp};
use crate::convert::Want;
use crate::hub::{Codec, Hub, Item};

/// Without a receiver report for this long the controller is taken as gone.
const RTCP_TIMEOUT: Duration = Duration::from_secs(30);
/// "Port unreachable" answers for this long end the stream at once...
const REFUSED_END: Duration = Duration::from_secs(1);
/// ...but not in the first seconds, while the controller may still be opening its port.
const PROBATION: Duration = Duration::from_secs(10);
const SR_INTERVAL: Duration = Duration::from_secs(1);
/// Pacing of a frame's packets: a pause after every so many.
const PACE_PACKETS: usize = 4;
const PACE_PAUSE: Duration = Duration::from_millis(2);

pub struct Params {
    pub stream: String,
    /// What the client accepts (H.264, plus what the owner chose for it).
    pub want: Want,
    /// How the subscription shows on the status page.
    pub label: String,
    /// The controller's video bitrate, kbit/s (0 = none given).
    pub kbps: u32,
    pub video_sock: std::net::UdpSocket,
    pub video_dst: SocketAddr,
    pub video_key: [u8; 16],
    pub video_salt: [u8; 14],
    pub video_ssrc: u32,
    pub payload_type: u8,
    pub mtu: u16,
    pub audio_sock: std::net::UdpSocket,
    /// Sound, when the controller asked for Opus and the stream can give it.
    pub audio: Option<AudioParams>,
    /// The microphone is muted in Home: no sound is sent.
    pub muted: Arc<AtomicBool>,
    /// The controller's voice for the camera's speaker (its RTSP backchannel), when the camera has one.
    pub talk: Option<TalkParams>,
    /// HKSV3 multi-tier live view: H.265 (RFC 7798), and frames stamped with the live clock.
    pub hevc: bool,
}

/// Talk: the controller sends Opus on the audio socket, SRTP with the audio key, while the talk button is on.
pub struct TalkParams {
    pub key: [u8; 16],
    pub salt: [u8; 14],
    pub talker: crate::talk::Talker,
    /// The speaker is muted in Home: the voice is dropped.
    pub muted: Arc<AtomicBool>,
}

pub struct AudioParams {
    pub dst: SocketAddr,
    pub key: [u8; 16],
    pub salt: [u8; 14],
    pub ssrc: u32,
    pub payload_type: u8,
    /// How much sound the controller wants per packet, in ms.
    pub packet_ms: u8,
    /// HomeKit counts Opus RTP time at the negotiated sample rate (16 kHz), not Opus's usual 48 kHz.
    pub clock_hz: u32,
}

/// A new size or bitrate for a running view (HomeKit Reconfigure).
pub struct Retarget {
    pub stream: String,
    /// The video part; the sound stays as the view started.
    pub want: Want,
    pub kbps: u32,
}

/// A running live view. Dropping it stops it.
pub struct Stream {
    task: tokio::task::JoinHandle<()>,
    retarget: tokio::sync::mpsc::UnboundedSender<Retarget>,
    finished: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    sent: Arc<std::sync::atomic::AtomicU32>,
}

impl Stream {
    pub fn start(hub: Arc<Hub>, p: Params) -> std::io::Result<Stream> {
        p.video_sock.set_nonblocking(true)?;
        p.audio_sock.set_nonblocking(true)?;
        let finished = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let sent = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let (f, pa, se) = (finished.clone(), paused.clone(), sent.clone());
        let (retarget, rrx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let label = p.label.clone();
            let why = run(hub, p, pa, se, rrx).await;
            info!(client = %label, "HomeKit live view ended: {why}");
            f.store(true, Ordering::Relaxed);
        });
        Ok(Stream { task, retarget, finished, paused, sent })
    }

    /// Reconfigure: a new bitrate, or a new size (another stream).
    pub fn retarget(&self, r: Retarget) {
        let _ = self.retarget.send(r);
    }

    /// True when it ended by itself (the controller went away, the stream ended).
    pub fn finished(&self) -> bool {
        self.finished.load(Ordering::Relaxed)
    }

    /// Video packets sent so far.
    pub fn packets(&self) -> u32 {
        self.sent.load(Ordering::Relaxed)
    }

    /// Suspend and Resume: no media while paused, the session stays.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The video packetizer of a live view.
enum Video {
    H264(Packetizer),
    H265(super::h265rtp::Packetizer),
}

impl Video {
    fn frame(&mut self, nals: &[&[u8]], ts: u32) -> Vec<Vec<u8>> {
        match self {
            Video::H264(p) => p.frame(nals, ts),
            Video::H265(p) => p.frame(nals, ts),
        }
    }

    fn packets(&self) -> u32 {
        match self {
            Video::H264(p) => p.packets,
            Video::H265(p) => p.packets,
        }
    }

    fn octets(&self) -> u32 {
        match self {
            Video::H264(p) => p.octets,
            Video::H265(p) => p.octets,
        }
    }
}

/// Splits an access unit into RTP packets (RFC 6184, non-interleaved:
/// single NAL units and FU-A fragments).
pub struct Packetizer {
    pub payload_type: u8,
    pub ssrc: u32,
    pub seq: u16,
    /// Payload bytes per packet.
    pub max: usize,
    sps: Vec<u8>,
    pps: Vec<u8>,
    pub packets: u32,
    pub octets: u32,
}

impl Packetizer {
    pub fn new(payload_type: u8, ssrc: u32, seq: u16, mtu: u16) -> Self {
        let max = (mtu as usize).clamp(400, 1500) - 12 - srtp::TAG;
        Self { payload_type, ssrc, seq, max, sps: Vec::new(), pps: Vec::new(), packets: 0, octets: 0 }
    }

    /// Parameter sets from the stream description, used until the stream sends its own.
    pub fn set_parameter_sets(&mut self, sps: &[u8], pps: &[u8]) {
        self.sps = sps.to_vec();
        self.pps = pps.to_vec();
    }

    fn header(&mut self, marker: bool, ts: u32) -> Vec<u8> {
        let mut p = Vec::with_capacity(self.max + 12 + srtp::TAG);
        p.extend([0x80, (marker as u8) << 7 | (self.payload_type & 0x7F)]);
        p.extend(self.seq.to_be_bytes());
        p.extend(ts.to_be_bytes());
        p.extend(self.ssrc.to_be_bytes());
        self.seq = self.seq.wrapping_add(1);
        p
    }

    fn nal(&mut self, nal: &[u8], last: bool, ts: u32, out: &mut Vec<Vec<u8>>) {
        if nal.len() <= self.max {
            let mut p = self.header(last, ts);
            p.extend(nal);
            out.push(p);
            return;
        }
        let (indicator, ty) = (nal[0] & 0xE0 | 28, nal[0] & 0x1F);
        let chunks: Vec<&[u8]> = nal[1..].chunks(self.max - 2).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let end = i + 1 == chunks.len();
            let mut p = self.header(end && last, ts);
            p.extend([indicator, ((i == 0) as u8) << 7 | (end as u8) << 6 | ty]);
            p.extend(*chunk);
            out.push(p);
        }
    }

    /// The packets of one access unit. A key frame that comes without
    /// parameter sets gets the last ones seen put in front; access unit
    /// delimiters and SEI are left out, as HomeKit expects.
    pub fn frame(&mut self, nals: &[&[u8]], ts: u32) -> Vec<Vec<u8>> {
        let (mut idr, mut has_sps) = (false, false);
        for n in nals.iter().filter(|n| !n.is_empty()) {
            match n[0] & 0x1F {
                7 => {
                    self.sps = n.to_vec();
                    has_sps = true;
                }
                8 => self.pps = n.to_vec(),
                5 => idr = true,
                _ => {}
            }
        }
        let mut send: Vec<&[u8]> = Vec::new();
        let (sps, pps) = (self.sps.clone(), self.pps.clone());
        if idr && !has_sps && !sps.is_empty() && !pps.is_empty() {
            send.push(&sps);
            send.push(&pps);
        }
        send.extend(nals.iter().filter(|n| !n.is_empty() && !matches!(n[0] & 0x1F, 6 | 9)));
        let mut out = Vec::new();
        for (i, n) in send.iter().enumerate() {
            self.nal(n, i + 1 == send.len(), ts, &mut out);
        }
        self.packets = self.packets.wrapping_add(out.len() as u32);
        self.octets = self.octets.wrapping_add(out.iter().map(|p| p.len() as u32 - 12).sum::<u32>());
        out
    }
}

/// An RTCP sender report with a source description, as one compound packet.
pub fn sender_report(ssrc: u32, rtp_ts: u32, packets: u32, octets: u32, now: SystemTime) -> Vec<u8> {
    let since = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let ntp_sec = since.as_secs() + 2_208_988_800;
    let ntp_frac = ((since.subsec_nanos() as u64) << 32) / 1_000_000_000;
    let mut p = vec![0x80, 200, 0, 6];
    for v in [ssrc, ntp_sec as u32, ntp_frac as u32, rtp_ts, packets, octets] {
        p.extend(v.to_be_bytes());
    }
    let start = p.len();
    p.extend([0x81, 202, 0, 0]);
    p.extend(ssrc.to_be_bytes());
    let cname = b"umfula";
    p.extend([1, cname.len() as u8]);
    p.extend(cname);
    p.push(0);
    while (p.len() - start) % 4 != 0 {
        p.push(0);
    }
    p[start + 3] = ((p.len() - start) / 4 - 1) as u8;
    p
}

/// Samples (at 48 kHz) in one Opus frame, from its first byte (RFC 6716, 3.1).
pub fn opus_frame_samples(toc: u8) -> u32 {
    let config = toc >> 3;
    match config {
        0..=11 => [480, 960, 1920, 2880][(config & 3) as usize],
        12..=15 => [480, 960][(config & 1) as usize],
        _ => [120, 240, 480, 960][(config & 3) as usize],
    }
}

/// Several Opus frames of one kind as a single packet (RFC 6716, 3.2: one
/// frame as it is, more with "code 3" and each length but the last).
pub fn pack_opus(frames: &[Bytes]) -> Option<Vec<u8>> {
    let first = frames.first()?;
    if frames.len() == 1 {
        return Some(first.to_vec());
    }
    // Only plain single-frame packets can be joined.
    if frames.iter().any(|f| f.is_empty() || f[0] & 3 != 0 || f[0] & 0xFC != first[0] & 0xFC) || frames.len() > 48 {
        return None;
    }
    let mut out = vec![first[0] & 0xFC | 3, 0x80 | frames.len() as u8];
    for f in &frames[..frames.len() - 1] {
        let l = f.len() - 1;
        if l < 252 {
            out.push(l as u8);
        } else {
            out.extend([(252 + ((l - 252) & 3)) as u8, ((l - 252) >> 2) as u8]);
        }
    }
    for f in frames {
        out.extend(&f[1..]);
    }
    Some(out)
}

/// The sound side of a live view.
struct AudioOut {
    track: usize,
    srtp: Srtp,
    p: AudioParams,
    seq: u16,
    next_ts: u32,
    packets: u32,
    octets: u32,
    /// Frames waiting to fill a packet, and how many samples (48 kHz) they hold.
    pending: Vec<Bytes>,
    pending_samples: u32,
    last_sent: Option<Instant>,
}

impl AudioOut {
    /// Takes one Opus frame; returns a packet once enough sound for one is there.
    fn push(&mut self, frame: &Bytes) -> Option<Vec<u8>> {
        if frame.is_empty() {
            return None;
        }
        self.pending_samples += opus_frame_samples(frame[0]);
        self.pending.push(frame.clone());
        if self.pending_samples < self.p.packet_ms.max(20) as u32 * 48 {
            return None;
        }
        let frames = std::mem::take(&mut self.pending);
        let samples = std::mem::take(&mut self.pending_samples);
        let payload = pack_opus(&frames)?;
        let mut pkt = Vec::with_capacity(12 + payload.len() + srtp::TAG);
        pkt.extend([0x80, self.p.payload_type & 0x7F]);
        pkt.extend(self.seq.to_be_bytes());
        pkt.extend(self.next_ts.to_be_bytes());
        pkt.extend(self.p.ssrc.to_be_bytes());
        pkt.extend(&payload);
        self.seq = self.seq.wrapping_add(1);
        // Each packet follows the last by exactly the sound it carries.
        self.next_ts = self.next_ts.wrapping_add((samples as u64 * self.p.clock_hz as u64 / 48_000) as u32);
        self.packets = self.packets.wrapping_add(1);
        self.octets = self.octets.wrapping_add(payload.len() as u32);
        self.last_sent = Some(Instant::now());
        self.srtp.protect_rtp(&mut pkt);
        Some(pkt)
    }
}

fn refused(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::ConnectionRefused
}

/// The same stream apart from the bitrate ask.
fn same_tier(a: &Want, b: &Want) -> bool {
    Want { max_kbps: None, ..a.clone() } == Want { max_kbps: None, ..b.clone() }
}

/// The first video track and its fmtp, when it is in the codec the view sends (H.265 for HKSV3, else H.264).
fn video_track(info: &crate::hub::StreamInfo, hevc: bool) -> Option<(usize, Option<String>)> {
    let (i, t) = info.tracks.iter().enumerate().find(|(_, t)| t.is_video())?;
    (t.codec == if hevc { Codec::H265 } else { Codec::H264 }).then(|| (i, t.fmtp.clone()))
}

fn opus_track(info: &crate::hub::StreamInfo) -> Option<usize> {
    info.tracks.iter().position(|t| !t.is_video() && t.rtpmap.as_deref().is_some_and(|r| r.to_ascii_lowercase().starts_with("opus/")))
}

async fn run(
    hub: Arc<Hub>,
    p: Params,
    paused: Arc<AtomicBool>,
    sent: Arc<std::sync::atomic::AtomicU32>,
    mut retargets: tokio::sync::mpsc::UnboundedReceiver<Retarget>,
) -> String {
    let nowhere = SocketAddr::from(([0, 0, 0, 0], 0));
    let (Ok(video), Ok(audio)) = (UdpSocket::from_std(p.video_sock), UdpSocket::from_std(p.audio_sock)) else {
        return "the UDP sockets could not be used".into();
    };
    // Connected, so "port unreachable" comes back as an error and tells us the controller is gone.
    if let Err(e) = video.connect(p.video_dst).await {
        return format!("cannot reach {}: {e}", p.video_dst);
    }
    let Some(mut sub) = hub.subscribe_want(&p.stream, &p.want, nowhere, &p.label).await else {
        return format!("no stream {}", p.stream);
    };
    sub.client.want_kbps.store(p.kbps, Ordering::Relaxed);
    let Some(info) = sub.wait_info(Duration::from_secs(12)).await else {
        return format!("{} gave no picture in time", p.stream);
    };
    if !info.tracks.iter().any(|t| t.is_video()) {
        return format!("{} has no video", p.stream);
    }
    let Some((mut track, fmtp)) = video_track(&info, p.hevc) else {
        return format!("{} is not {} and was not converted", p.stream, if p.hevc { "H.265" } else { "H.264" });
    };
    // Sound: the stream's Opus track, when the controller asked for Opus.
    let opus = opus_track(&info);
    let mut sound = match (p.audio, opus) {
        (Some(a), Some(track)) => match audio.connect(a.dst).await {
            Ok(()) => Some(AudioOut {
                track,
                srtp: Srtp::new(&a.key, &a.salt),
                p: a,
                seq: rand::random(),
                next_ts: rand::random(),
                packets: 0,
                octets: 0,
                pending: Vec::new(),
                pending_samples: 0,
                last_sent: None,
            }),
            Err(_) => None,
        },
        _ => None,
    };
    // Talk: the controller's SRTP opened with its own key (one Srtp per direction).
    let mut talk = p.talk.map(|t| (Srtp::new(&t.key, &t.salt), t));
    let talk_t0 = Instant::now();
    info!(client = %p.label, stream = %sub.stream.name, to = %p.video_dst, sound = sound.is_some(), talk = talk.is_some(), "HomeKit live view started");
    let mut srtp = Srtp::new(&p.video_key, &p.video_salt);
    let mut pk = if p.hevc {
        let mut h = super::h265rtp::Packetizer::new(p.payload_type, p.video_ssrc, rand::random(), p.mtu);
        if let Some((vps, sps, pps)) = fmtp.as_deref().and_then(super::h265rtp::params_from_fmtp) {
            h.set_parameter_sets(&vps, &sps, &pps);
        }
        Video::H265(h)
    } else {
        let mut pk = Packetizer::new(p.payload_type, p.video_ssrc, rand::random(), p.mtu);
        if let Some((sps, pps)) = fmtp.as_deref().and_then(crate::h264::parameter_sets_from_fmtp) {
            pk.set_parameter_sets(&sps, &pps);
        }
        Video::H264(pk)
    };
    // HKSV3: (last source time, last time sent) for stamping with the live clock.
    let mut stamp: Option<(u32, u32)> = None;
    let mut ts_offset: u32 = rand::random();
    // Reconfigure: where the view is going (stream, want, bitrate), the stream it is moving to
    // (being subscribed, then waiting for its key frame), and the RTP time last sent.
    let (mut stream_now, mut want_now, mut kbps_now) = (p.stream.clone(), p.want.clone(), p.kbps);
    let mut switching: Option<tokio::task::JoinHandle<Option<crate::hub::Subscription>>> = None;
    let mut next: Option<crate::hub::Subscription> = None;
    let mut last_ts: Option<u32> = None;
    let mut rebase = false;
    let started = Instant::now();
    let mut last_rx = Instant::now();
    let mut refused_since: Option<Instant> = None;
    let mut need_key = true;
    // The last frame's RTP time and when it was sent, for the sender reports.
    let mut last_frame: Option<(u32, Instant)> = None;
    let mut reports = tokio::time::interval(SR_INTERVAL);
    let mut rx_buf = [0u8; 1500];
    let mut arx_buf = [0u8; 1500];
    let mut backlog: Vec<Arc<Item>> = sub.start_live();
    backlog.reverse();
    loop {
        if last_rx.elapsed() > RTCP_TIMEOUT {
            return "no reports from the controller for 30 s".into();
        }
        if let Some(since) = refused_since
            && since.elapsed() > REFUSED_END
            && started.elapsed() > PROBATION
        {
            return "the controller closed its port".into();
        }
        let cached = !backlog.is_empty();
        let item = if let Some(item) = backlog.pop() {
            Some(item)
        } else {
            tokio::select! {
                item = sub.rx.recv() => match item {
                    Ok(item) => Some(item),
                    Err(RecvError::Lagged(n)) => {
                        sub.client.dropped.fetch_add(n, Ordering::Relaxed);
                        need_key = true;
                        None
                    }
                    Err(RecvError::Closed) => return "the stream ended".into(),
                },
                r = video.recv(&mut rx_buf) => {
                    match r {
                        Ok(_) => { last_rx = Instant::now(); refused_since = None; }
                        Err(e) if refused(&e) => { refused_since.get_or_insert_with(Instant::now); }
                        Err(_) => {}
                    }
                    None
                }
                // Audio reports count as a sign of life too; RTP on it is the controller's voice.
                r = audio.recv(&mut arx_buf) => {
                    if let Ok(n) = r {
                        last_rx = Instant::now();
                        let rtcp = n > 1 && (192..=223).contains(&arx_buf[1]);
                        if let (false, Some((srtp, t))) = (rtcp, talk.as_mut()) {
                            let mut pkt = arx_buf[..n].to_vec();
                            match srtp.unprotect_rtp(&mut pkt) {
                                Some(r) if !t.muted.load(Ordering::Relaxed) && !r.is_empty() => {
                                    t.talker.send(talk_t0.elapsed().as_micros() as i64, pkt[r].to_vec());
                                }
                                Some(_) => {}
                                None => debug!(client = %p.label, "HomeKit: a sound packet from the controller did not authenticate"),
                            }
                        }
                    }
                    None
                }
                _ = reports.tick() => {
                    if let Some((ts, at)) = last_frame {
                        let now_ts = ts.wrapping_add((at.elapsed().as_micros() as u64 * 9 / 100) as u32);
                        let mut sr = sender_report(p.video_ssrc, now_ts, pk.packets(), pk.octets(), SystemTime::now());
                        srtp.protect_rtcp(&mut sr);
                        if let Err(e) = video.send(&sr).await && refused(&e) {
                            refused_since.get_or_insert_with(Instant::now);
                        }
                    }
                    if let Some(a) = sound.as_mut() && let Some(at) = a.last_sent {
                        let now_ts = a.next_ts.wrapping_add((at.elapsed().as_micros() as u64 * a.p.clock_hz as u64 / 1_000_000) as u32);
                        let mut sr = sender_report(a.p.ssrc, now_ts, a.packets, a.octets, SystemTime::now());
                        a.srtp.protect_rtcp(&mut sr);
                        let _ = audio.send(&sr).await;
                    }
                    None
                }
                _ = sub.info.changed() => return "the stream changed its format".into(),
                Some(rt) = retargets.recv() => {
                    let mut want = rt.want;
                    want.audio = p.want.audio.clone();
                    want.no_audio = p.want.no_audio;
                    kbps_now = rt.kbps;
                    if rt.stream == stream_now && same_tier(&want, &want_now) {
                        // Only the bitrate: the conversion follows the new ask.
                        sub.client.want_kbps.store(kbps_now, Ordering::Relaxed);
                        if let Some(n) = &next {
                            n.client.want_kbps.store(kbps_now, Ordering::Relaxed);
                        }
                        info!(client = %p.label, kbps = kbps_now, "HomeKit live view: new bitrate");
                    } else {
                        info!(client = %p.label, from = %stream_now, to = %rt.stream, want = %want.spec(), kbps = kbps_now, "HomeKit live view: moving to another size");
                        stream_now = rt.stream;
                        want_now = want;
                        next = None;
                        if let Some(h) = switching.take() {
                            h.abort();
                        }
                        let (hub, s, w, label) = (hub.clone(), stream_now.clone(), want_now.clone(), p.label.clone());
                        switching = Some(tokio::spawn(async move { hub.subscribe_want(&s, &w, nowhere, &label).await }));
                    }
                    None
                }
                r = async { match switching.as_mut() { Some(h) => h.await.ok().flatten(), None => std::future::pending().await } } => {
                    switching = None;
                    match r {
                        Some(n) => {
                            n.client.want_kbps.store(kbps_now, Ordering::Relaxed);
                            // A key frame soon makes the move quick.
                            if let Some(base) = n.stream.derive.as_ref().and_then(|d| hub.get(&d.base)) {
                                base.want_key_frame();
                            }
                            next = Some(n);
                        }
                        None => info!(client = %p.label, "HomeKit live view: the other size could not be read, staying"),
                    }
                    None
                }
                r = async { match next.as_mut() { Some(n) => n.rx.recv().await, None => std::future::pending().await } } => {
                    match r {
                        Ok(item) => {
                            let new_info = next.as_ref().and_then(|n| n.info.borrow().clone());
                            let video = new_info.as_deref().and_then(|i| video_track(i, p.hevc));
                            match (&*item, video) {
                                (Item::Frame { track: tr, key: true, .. }, Some((vt, fmtp))) if *tr == vt => {
                                    // Its key frame: move over.
                                    sub = next.take().expect("next");
                                    sub.info.mark_unchanged();
                                    track = vt;
                                    match &mut pk {
                                        Video::H264(h) => {
                                            if let Some((sps, pps)) = fmtp.as_deref().and_then(crate::h264::parameter_sets_from_fmtp) {
                                                h.set_parameter_sets(&sps, &pps);
                                            }
                                        }
                                        Video::H265(h) => {
                                            if let Some((vps, sps, pps)) = fmtp.as_deref().and_then(super::h265rtp::params_from_fmtp) {
                                                h.set_parameter_sets(&vps, &sps, &pps);
                                            }
                                        }
                                    }
                                    let new_opus = new_info.as_deref().and_then(opus_track);
                                    if let Some(a) = sound.as_mut() {
                                        match new_opus {
                                            Some(t) => a.track = t,
                                            None => sound = None,
                                        }
                                    }
                                    backlog.clear();
                                    rebase = true;
                                    info!(client = %p.label, stream = %sub.stream.name, "HomeKit live view moved");
                                    Some(item)
                                }
                                _ => None,
                            }
                        }
                        Err(RecvError::Lagged(_)) => None,
                        Err(RecvError::Closed) => {
                            next = None;
                            None
                        }
                    }
                }
            }
        };
        let Some(item) = item else { continue };
        let Item::Frame { track: tr, timestamp, key, data } = &*item else { continue };
        if let Some(a) = sound.as_mut() && *tr == a.track {
            // Sound starts with the picture, and stops while muted or paused.
            if need_key || paused.load(Ordering::Relaxed) || p.muted.load(Ordering::Relaxed) {
                a.pending.clear();
                a.pending_samples = 0;
                continue;
            }
            if let Some(pkt) = a.push(data) {
                sub.client.bytes.fetch_add(pkt.len() as u64, Ordering::Relaxed);
                let _ = audio.send(&pkt).await;
            }
            continue;
        }
        if *tr != track {
            continue;
        }
        if paused.load(Ordering::Relaxed) {
            need_key = true;
            continue;
        }
        if need_key && !key {
            continue;
        }
        need_key = false;
        if rebase {
            // The new stream's clock is its own: carry on one frame (at 30 fps) after the last.
            if let Some(last) = last_ts {
                ts_offset = last.wrapping_add(3000).wrapping_sub(*timestamp);
            }
            rebase = false;
        }
        let ts = if p.hevc {
            // A viewer plays cached pictures jumpily for the whole view if they keep their old times: they go
            // out on the live clock, each later than the last; live ones keep the source's spacing.
            let live = ts_offset.wrapping_add((started.elapsed().as_micros() as u64 * 9 / 100) as u32);
            let out = match stamp {
                None => live,
                Some((_, last)) if cached => if live.wrapping_sub(last) as i32 > 0 { live } else { last.wrapping_add(1) },
                Some((src, last)) => {
                    let step = timestamp.wrapping_sub(src);
                    last.wrapping_add(if step == 0 || step > 90_000 * 5 { 1 } else { step })
                }
            };
            stamp = Some((*timestamp, out));
            out
        } else {
            timestamp.wrapping_add(ts_offset)
        };
        last_ts = Some(ts);
        let nals = crate::rtp::nal_units(data);
        let packets = pk.frame(&nals, ts);
        last_frame = Some((ts, Instant::now()));
        sub.client.frames.fetch_add(1, Ordering::Relaxed);
        sub.client.playing.store(true, Ordering::Relaxed);
        for (n, mut pkt) in packets.into_iter().enumerate() {
            // A key frame is hundreds of packets, and the start of a view sends the cached pictures
            // on top: sent in one go they overrun Wi-Fi and receive buffers. A short pause every
            // few packets keeps it to about 20 Mbit/s.
            if n % PACE_PACKETS == PACE_PACKETS - 1 {
                tokio::time::sleep(PACE_PAUSE).await;
            }
            srtp.protect_rtp(&mut pkt);
            sub.client.bytes.fetch_add(pkt.len() as u64, Ordering::Relaxed);
            match video.send(&pkt).await {
                Ok(_) => {
                    sent.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) if refused(&e) => {
                    refused_since.get_or_insert_with(Instant::now);
                }
                Err(e) => debug!(client = %p.label, "HomeKit live view send: {e}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_units_go_whole_and_large_ones_in_fragments() {
        let mut pk = Packetizer::new(99, 0x01020304, 10, 500);
        let big: Vec<u8> = std::iter::once(0x65).chain((0..1000u32).map(|i| i as u8)).collect();
        let (sps, pps, aud) = ([0x67u8, 1, 2, 3], [0x68u8, 4], [0x09u8, 0xF0]);
        let out = pk.frame(&[&aud, &sps, &pps, &big], 9000);
        // SPS, PPS, then the IDR slice in fragments; the delimiter is left out.
        assert_eq!(out[0][12..], sps);
        assert_eq!(out[1][12..], pps);
        assert_eq!(out[0][1], 99, "no marker before the end of the access unit");
        let frags = &out[2..];
        assert!(frags.len() >= 3);
        assert_eq!(frags[0][12], 0x60 | 28);
        assert_eq!(frags[0][13], 0x80 | 5, "start");
        assert_eq!(frags[frags.len() - 1][13], 0x40 | 5, "end");
        assert_eq!(frags[frags.len() - 1][1], 0x80 | 99, "marker on the last packet");
        let joined: Vec<u8> = frags.iter().flat_map(|p| p[14..].to_vec()).collect();
        assert_eq!(joined, big[1..]);
        assert!(out.iter().all(|p| p.len() <= 500 - srtp::TAG));
        let seqs: Vec<u16> = out.iter().map(|p| u16::from_be_bytes([p[2], p[3]])).collect();
        assert_eq!(seqs, (10..10 + out.len() as u16).collect::<Vec<_>>());
        assert_eq!(pk.packets as usize, out.len());

        // A later key frame without parameter sets gets the remembered ones.
        let out = pk.frame(&[&[0x65, 1, 2]], 18000);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0][12..], sps);
        // An ordinary frame does not.
        assert_eq!(pk.frame(&[&[0x41, 1, 2]], 27000).len(), 1);
    }

    #[test]
    fn opus_frames_are_measured_and_joined() {
        // SILK wideband 20 ms (config 9), CELT fullband 20 ms (config 31), CELT 10 ms (config 30).
        assert_eq!(opus_frame_samples(9 << 3), 960);
        assert_eq!(opus_frame_samples(31 << 3), 960);
        assert_eq!(opus_frame_samples(30 << 3), 480);
        let toc = 31 << 3;
        let (a, b) = (Bytes::from(vec![toc, 1, 2, 3]), Bytes::from(vec![toc, 4, 5]));
        assert_eq!(pack_opus(std::slice::from_ref(&a)).unwrap(), a.to_vec());
        // Code 3, variable sizes, two frames; the first frame's length (3); then both bodies.
        assert_eq!(pack_opus(&[a.clone(), b]).unwrap(), vec![toc | 3, 0x82, 3, 1, 2, 3, 4, 5]);
        let long = Bytes::from(std::iter::once(toc).chain(std::iter::repeat_n(7, 300)).collect::<Vec<u8>>());
        let joined = pack_opus(&[long, a.clone()]).unwrap();
        assert_eq!(&joined[..4], &[toc | 3, 0x82, 252, 12], "300 = 252 + 0 + 4 * 12");
        assert!(pack_opus(&[a, Bytes::from(vec![9 << 3, 1])]).is_none(), "different kinds do not join");
    }

    #[test]
    fn sound_packets_follow_each_other_by_their_length() {
        let p = AudioParams { dst: "127.0.0.1:9".parse().unwrap(), key: [1; 16], salt: [2; 14], ssrc: 7, payload_type: 110, packet_ms: 40, clock_hz: 16_000 };
        let mut a = AudioOut { track: 1, srtp: Srtp::new(&p.key, &p.salt), p, seq: 100, next_ts: 5000, packets: 0, octets: 0, pending: Vec::new(), pending_samples: 0, last_sent: None };
        let frame = Bytes::from(vec![31 << 3, 9, 9]);
        assert!(a.push(&frame).is_none(), "20 ms is half a packet");
        let pkt = a.push(&frame).expect("40 ms fill one");
        assert_eq!(&pkt[..12], &[0x80, 110, 0, 100, 0, 0, 0x13, 0x88, 0, 0, 0, 7]);
        assert_eq!(a.next_ts, 5000 + 640, "40 ms at 16 kHz");
        assert_eq!(a.seq, 101);
    }

    #[test]
    fn sender_report_layout() {
        let sr = sender_report(0xAABBCCDD, 1234, 5, 600, UNIX_EPOCH + Duration::from_millis(1500));
        assert_eq!(&sr[..8], &[0x80, 200, 0, 6, 0xAA, 0xBB, 0xCC, 0xDD]);
        assert_eq!(u32::from_be_bytes(sr[8..12].try_into().unwrap()), 2_208_988_801);
        assert_eq!(u32::from_be_bytes(sr[12..16].try_into().unwrap()), 0x8000_0000);
        assert_eq!(u32::from_be_bytes(sr[16..20].try_into().unwrap()), 1234);
        assert_eq!(sr.len() % 4, 0);
        assert_eq!(sr[28..30], [0x81, 202]);
        assert_eq!((sr[31] as usize + 1) * 4, sr.len() - 28);
    }
}
