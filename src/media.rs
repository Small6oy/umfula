//! Media socket for connector processes (the Matter camera program).
//!
//! A connector reads a stream over a Unix socket instead of RTSP (on Windows, which has no Unix sockets in tokio:
//! a TCP port on 127.0.0.1, and the connector's first line must be the secret token umfula gave it, see
//! [`Listener`]):
//!
//! - connector: `OPEN <stream>\n`, umfula answers INFO (or END);
//!   `OPEN <stream> audio\n` opens the stream's AAC track instead;
//!   `OPEN <stream> opus\n` opens its sound as Opus (the Matter
//!   camera's live view): answered at once, and re-encoded only between PLAY
//!   and STOP when the stream's sound is not Opus already;
//! - connector: `PLAY\n` / `STOP\n` start and stop frames;
//! - connector: `SNAP <width> <quality>\n` asks for one JPEG of the stream
//!   now (width 0 = the camera's size, quality 1-100); umfula answers
//!   PICTURE or NOPICTURE and the connection stays usable;
//! - connector: `TALK <stream>\n` opens the camera's speaker (its RTSP backchannel, `talk.rs`): umfula
//!   answers INFO `codec=opus backchannel=...` or END (why not), then the connector sends type 6 TALK
//!   messages (one Opus packet each, timestamp in µs); closing the connection ends the backchannel;
//! - connector: `MOTION <stream>\n` follows the stream's motion (the motion source HomeKit uses): umfula
//!   sends type 7 MOTION messages, `on`, `off` or `none` (no motion source), first the state now, then
//!   each change, until the connector closes the connection. `MOTION <stream> boxes\n` adds where the
//!   moving objects are: `on x0,y0,x1,y1;...` (0-1 of the frame, the camera's own detections only),
//!   sent again when they change;
//! - umfula: messages of a 16-byte header (type u8, flags u8, 0 u16,
//!   length u32 BE, timestamp in µs i64 BE) and a payload.
//!   Type 1 INFO `codec=h264 width=W height=H\n` (audio: `codec=aac
//!   profile=2 rate=16000 channels=1 samples=1024\n`), 2 FRAME (Annex-B access
//!   unit, flags bit 0 = key frame; audio: one raw AAC access unit), 3 END (reason text), 4 PICTURE (a
//!   JPEG), 5 NOPICTURE (reason text).
//!
//! OPEN does not hold the stream: umfula answers from what it knows, and only
//! asks the source when it has never seen it. The stream is subscribed only
//! between PLAY and STOP, so a connector that is idle costs nothing.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, info};

use crate::hub::{Codec, Hub, Item, StreamInfo, Subscription};
use crate::outputs::snapshot::Snapshots;

#[cfg(unix)]
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
#[cfg(not(unix))]
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

/// Where connectors reach umfula. Unix: a socket file in the client's folder. Elsewhere: a TCP port on
/// 127.0.0.1 that any local program could reach, so each connection must start with a secret token.
pub struct Listener {
    #[cfg(unix)]
    inner: tokio::net::UnixListener,
    #[cfg(not(unix))]
    inner: tokio::net::TcpListener,
    #[cfg(not(unix))]
    token: String,
}

impl Listener {
    /// Opens the media socket for a client whose files are in `dir`. Returns it and the address to give
    /// the connector in `UMFULA_SOCK`: the socket's path, or `tcp:127.0.0.1:<port>#<token>`.
    pub fn bind(dir: &std::path::Path) -> anyhow::Result<(Self, std::ffi::OsString)> {
        #[cfg(unix)]
        {
            use anyhow::Context;
            let sock = dir.join("media.sock");
            let _ = std::fs::remove_file(&sock);
            let inner = tokio::net::UnixListener::bind(&sock).with_context(|| format!("binding {}", sock.display()))?;
            Ok((Self { inner }, sock.into_os_string()))
        }
        #[cfg(not(unix))]
        {
            let _ = dir;
            let std = std::net::TcpListener::bind(("127.0.0.1", 0))?;
            std.set_nonblocking(true)?;
            let port = std.local_addr()?.port();
            let token = format!("{:032x}", rand::random::<u128>());
            let addr = format!("tcp:127.0.0.1:{port}#{token}");
            Ok((Self { inner: tokio::net::TcpListener::from_std(std)?, token }, addr.into()))
        }
    }

    async fn accept(&self) -> std::io::Result<(OwnedReadHalf, OwnedWriteHalf)> {
        let (conn, _) = self.inner.accept().await?;
        #[cfg(not(unix))]
        conn.set_nodelay(true)?;
        Ok(conn.into_split())
    }

    /// Unix: nothing (the socket file is the client's own). Elsewhere: the connection's first line must be
    /// the token.
    async fn check(&self, _rd: &mut BufReader<OwnedReadHalf>) -> std::io::Result<()> {
        #[cfg(not(unix))]
        {
            let mut line = String::new();
            _rd.read_line(&mut line).await?;
            if line.trim_end().as_bytes() != self.token.as_bytes() {
                return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "wrong media token"));
            }
        }
        Ok(())
    }
}

const INFO: u8 = 1;
const FRAME: u8 = 2;
const END: u8 = 3;
const PICTURE: u8 = 4;
const NOPICTURE: u8 = 5;
const TALK: u8 = 6;
const MOTION: u8 = 7;

/// Serves one connector. `allowed` are the streams it may open; `label` is
/// how its subscriptions appear on the status page. `snapshots` answers
/// SNAP (None: SNAP gets NOPICTURE).
pub async fn serve(
    listener: Listener,
    hub: Arc<Hub>,
    allowed: Vec<String>,
    label: String,
    snapshots: Option<Arc<Snapshots>>,
    want: crate::convert::Want,
    motion: Option<Arc<crate::motion::Motion>>,
) {
    let listener = Arc::new(listener);
    loop {
        let Ok((rd, wr)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        let (hub, allowed, label, snapshots, want, motion) =
            (hub.clone(), allowed.clone(), label.clone(), snapshots.clone(), want.clone(), motion.clone());
        let listener = listener.clone();
        tokio::spawn(async move {
            let mut rd = BufReader::new(rd);
            if let Err(e) = listener.check(&mut rd).await {
                debug!(client = %label, "media connection refused: {e}");
                return;
            }
            if let Err(e) = handle((rd, wr), &hub, &allowed, &label, snapshots.as_deref(), &want, motion.as_deref()).await {
                debug!(client = %label, "media connection ended: {e}");
            }
        });
    }
}

fn nowhere() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], 0))
}

fn header(kind: u8, flags: u8, len: usize, ts_us: i64) -> [u8; 16] {
    let mut h = [0u8; 16];
    h[0] = kind;
    h[1] = flags;
    h[4..8].copy_from_slice(&(len as u32).to_be_bytes());
    h[8..16].copy_from_slice(&ts_us.to_be_bytes());
    h
}

async fn send(w: &mut (impl AsyncWriteExt + Unpin), kind: u8, flags: u8, ts: i64, body: &[u8]) -> std::io::Result<()> {
    w.write_all(&header(kind, flags, body.len(), ts)).await?;
    w.write_all(body).await
}

/// The video track, its description line and its RTP clock rate.
fn describe(info: &StreamInfo) -> Option<(usize, String, u32)> {
    let (i, t) = info.tracks.iter().enumerate().find(|(_, t)| t.is_video())?;
    let codec = match t.codec {
        Codec::H264 => "h264",
        Codec::H265 => "h265",
        _ => return None,
    };
    let (w, h) = t
        .fmtp
        .as_deref()
        .and_then(crate::h264::size_from_fmtp)
        .filter(|_| t.codec == Codec::H264)
        .unwrap_or((0, 0));
    Some((i, format!("codec={codec} width={w} height={h}\n"), 90_000))
}

/// The AAC track and its description line, from the AudioSpecificConfig in
/// the SDP (`config=`): object type (2 = AAC-LC), sample rate and channels.
/// The connector decides whether it can use it.
fn describe_audio(info: &StreamInfo) -> Option<(usize, String, u32)> {
    let (i, t) = info.tracks.iter().enumerate().find(|(_, t)| !t.is_video() && t.codec == Codec::Aac)?;
    let (aot, rate, channels) = asc(t.fmtp.as_deref()?)?;
    let samples = 1024; // AAC-LC frames; 960-sample framing is not signalled in RTP SDPs
    Some((i, format!("codec=aac profile={aot} rate={rate} channels={channels} samples={samples}\n"), t.clock_rate))
}

/// The stream's sound as Opus: the description, answered without starting a
/// conversion (a connector may open it just to check the codec). The track is
/// found on PLAY, in the converted stream.
fn describe_opus(info: &StreamInfo) -> Option<(usize, String, u32)> {
    info.tracks.iter().any(|t| !t.is_video()).then(|| (usize::MAX, "codec=opus rate=48000 channels=1\n".to_string(), 48_000))
}

fn is_opus(t: &crate::hub::Track) -> bool {
    crate::convert::AudioCodec::of(t) == Some(crate::convert::AudioCodec::Opus)
}

/// (object type, sample rate, channels) from an fmtp's `config=` hex.
fn asc(fmtp: &str) -> Option<(u8, u32, u8)> {
    const RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];
    let hex = fmtp.split(';').find_map(|p| {
        let (k, v) = p.trim().split_once('=')?;
        k.trim().eq_ignore_ascii_case("config").then(|| v.trim())
    })?;
    let b0 = u8::from_str_radix(hex.get(0..2)?, 16).ok()?;
    let b1 = u8::from_str_radix(hex.get(2..4)?, 16).ok()?;
    let aot = b0 >> 3;
    let idx = ((b0 & 7) << 1 | b1 >> 7) as usize;
    let channels = (b1 >> 3) & 0xf;
    Some((aot, *RATES.get(idx)?, channels))
}

async fn handle(
    (mut rd, mut wr): (BufReader<OwnedReadHalf>, OwnedWriteHalf),
    hub: &Hub,
    allowed: &[String],
    label: &str,
    snapshots: Option<&Snapshots>,
    want: &crate::convert::Want,
    motion: Option<&crate::motion::Motion>,
) -> std::io::Result<()> {
    let mut first = String::new();
    if rd.read_line(&mut first).await? == 0 {
        return Ok(());
    }
    let first = first.trim_end().to_string();
    if let Some(name) = first.strip_prefix("TALK ") {
        return talk(rd, wr, hub, allowed, label, name.trim()).await;
    }
    if let Some(rest) = first.strip_prefix("MOTION ") {
        let mut words = rest.split_whitespace();
        let name = words.next().unwrap_or("");
        let boxes = words.next() == Some("boxes");
        if !allowed.iter().any(|a| a == name) {
            return send(&mut wr, END, 0, 0, b"stream not allowed for this client").await;
        }
        let Some(motion) = motion else {
            return send(&mut wr, END, 0, 0, b"no motion source").await;
        };
        return follow_motion(rd, wr, motion, label, name, boxes).await;
    }
    let mut lines = rd.lines();
    let Some(rest) = first.strip_prefix("OPEN ").map(str::trim) else {
        return send(&mut wr, END, 0, 0, b"expected OPEN").await;
    };
    // `OPEN <stream> [audio|opus] [as=<spec>]`: `as` asks for a form (size, bitrate, `abr`), as the
    // connector's controller allocated it; taken where this build can convert.
    let (mut name, mut audio, mut opus, mut asked) = (rest, false, false, None);
    while let Some((n, last)) = name.rsplit_once(' ') {
        match last {
            "audio" => audio = true,
            "opus" => (audio, opus) = (true, true),
            s if s.starts_with("as=") => asked = Some(&s[3..]),
            _ => break,
        }
        name = n.trim();
    }
    let shaped;
    let want = match asked.map(crate::convert::Want::parse) {
        Some(Ok(a)) if crate::converter::available() => {
            shaped = crate::convert::Want::merge(&a, want);
            &shaped
        }
        Some(Err(e)) => return send(&mut wr, END, 0, 0, format!("bad form: {e}").as_bytes()).await,
        _ => want,
    };
    if !allowed.iter().any(|a| a == name) {
        return send(&mut wr, END, 0, 0, b"stream not allowed for this client").await;
    }
    let Some(state) = hub.streams().into_iter().find(|s| s.name == name) else {
        return send(&mut wr, END, 0, 0, b"no such stream").await;
    };
    let known = match state.info_now() {
        Some(i) => Some(i),
        None => match hub.subscribe(name, nowhere(), &format!("{label} (checking)")) {
            Some(mut s) => s.wait_info(Duration::from_secs(7)).await,
            None => None,
        },
    };
    // The connector takes only some formats (H.264): when the stream does
    // not fit, it gets the converted stream, described as converted.
    let converts = known.as_deref().is_some_and(|i| crate::convert::plan(i, want, state.measured()).changes());
    let known = if converts {
        match hub.subscribe_want(name, want, nowhere(), &format!("{label} (checking)")).await {
            Some(mut s) => s.wait_info(Duration::from_secs(12)).await,
            None => None,
        }
    } else {
        known
    };
    let described = known.as_deref().and_then(if opus {
        describe_opus
    } else if audio {
        describe_audio
    } else {
        describe
    });
    let Some((mut track, line, rate)) = described else {
        let why: &[u8] = if opus {
            b"no audio"
        } else if audio {
            b"no AAC audio"
        } else {
            b"no H.264 or H.265 video"
        };
        return send(&mut wr, END, 0, 0, why).await;
    };
    send(&mut wr, INFO, 0, 0, line.as_bytes()).await?;
    let label = if opus {
        format!("{label} (live sound)")
    } else if audio {
        format!("{label} (audio)")
    } else {
        label.to_string()
    };
    let label = label.as_str();
    // Opus: the client's own wants plus Opus sound (a conversion of the sound only, while playing).
    let want = &if opus { crate::convert::Want { audio: vec![crate::convert::AudioCodec::Opus], ..want.clone() } } else { want.clone() };

    let mut sub: Option<Subscription> = None;
    let mut clock = Clock::new(rate);
    let mut need_key = !audio;
    let mut out = Vec::new();
    loop {
        let next = async {
            match sub.as_mut() {
                Some(s) => Some(s.rx.recv().await),
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            line = lines.next_line() => match line?.as_deref().map(str::trim) {
                None => return Ok(()),
                Some("PLAY") if sub.is_none() => {
                    sub = hub.subscribe_want(name, want, nowhere(), label).await;
                    let Some(s) = sub.as_mut() else {
                        return send(&mut wr, END, 0, 0, b"stream removed").await;
                    };
                    if want.adaptive {
                        s.client.want_kbps.store(want.max_kbps.unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
                    }
                    if opus {
                        let found = s.wait_info(Duration::from_secs(12)).await.and_then(|i| i.tracks.iter().position(is_opus));
                        let Some(i) = found else {
                            return send(&mut wr, END, 0, 0, b"no Opus sound (conversion did not start)").await;
                        };
                        track = i;
                    }
                    info!(client = %label, stream = %name, "connector started watching");
                    need_key = !audio;
                    clock = Clock::new(rate);
                    // Start from the cached key frame (and what followed it), so the picture comes at once.
                    for item in s.start_live() {
                        forward(&mut wr, &item, track, audio, &mut need_key, &mut clock, &mut out, &sub).await?;
                    }
                }
                Some("STOP") => {
                    if sub.take().is_some() {
                        info!(client = %label, stream = %name, "connector stopped watching");
                    }
                }
                Some(cmd) if cmd.starts_with("SNAP") => {
                    let (width, quality) = snap_args(cmd);
                    match snapshots {
                        Some(s) => match s.get(name, width, quality).await {
                            Ok(jpeg) => send(&mut wr, PICTURE, 0, 0, &jpeg).await?,
                            Err(e) => send(&mut wr, NOPICTURE, 0, 0, e.1.as_bytes()).await?,
                        },
                        None => send(&mut wr, NOPICTURE, 0, 0, b"snapshots are not available").await?,
                    }
                }
                Some(_) => {}
            },
            item = next => match item {
                Some(Ok(item)) => {
                    forward(&mut wr, &item, track, audio, &mut need_key, &mut clock, &mut out, &sub).await?;
                }
                Some(Err(RecvError::Lagged(n))) => {
                    if let Some(c) = &sub {
                        c.client.dropped.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                    }
                    need_key = !audio;
                }
                Some(Err(RecvError::Closed)) | None => {
                    return send(&mut wr, END, 0, 0, b"stream ended").await;
                }
            },
        }
    }
}

/// `TALK <stream>`: the connector's Opus packets to the camera's speaker until it closes the connection.
async fn talk(
    mut rd: BufReader<OwnedReadHalf>,
    mut wr: OwnedWriteHalf,
    hub: &Hub,
    allowed: &[String],
    label: &str,
    name: &str,
) -> std::io::Result<()> {
    if !allowed.iter().any(|a| a == name) {
        return send(&mut wr, END, 0, 0, b"stream not allowed for this client").await;
    }
    let Some(state) = hub.streams().into_iter().find(|s| s.name == name) else {
        return send(&mut wr, END, 0, 0, b"no such stream").await;
    };
    let mut bc = match crate::talk::Backchannel::open(&state.cfg.source).await {
        Ok(b) => b,
        Err(e) => {
            info!(client = %label, stream = %name, "talk: {e:#}");
            return send(&mut wr, END, 0, 0, format!("{e:#}").as_bytes()).await;
        }
    };
    info!(client = %label, stream = %name, "talk: the camera's backchannel is open, {}", bc.offered);
    send(&mut wr, INFO, 0, 0, format!("codec=opus backchannel={}\n", bc.offered).as_bytes()).await?;
    let mut packets = 0u64;
    let ended: anyhow::Result<()> = loop {
        // fill_buf can be cancelled without losing bytes: the keep-alive goes out after 15 s of silence.
        match tokio::time::timeout(Duration::from_secs(15), rd.fill_buf()).await {
            Err(_) => {
                if let Err(e) = bc.keepalive().await {
                    break Err(e);
                }
                continue;
            }
            Ok(Ok([])) | Ok(Err(_)) => break Ok(()),
            Ok(Ok(_)) => {}
        }
        let mut h = [0u8; 16];
        if rd.read_exact(&mut h).await.is_err() {
            break Ok(());
        }
        let len = u32::from_be_bytes(h[4..8].try_into().unwrap()) as usize;
        if len > 64 << 10 {
            break Err(anyhow::anyhow!("talk message too long ({len} bytes)"));
        }
        let ts = i64::from_be_bytes(h[8..16].try_into().unwrap());
        let mut body = vec![0u8; len];
        if rd.read_exact(&mut body).await.is_err() {
            break Ok(());
        }
        if h[0] != TALK {
            continue;
        }
        if let Err(e) = bc.send(ts, &body).await {
            break Err(e);
        }
        packets += 1;
    };
    let received = bc.received().map(|(got, lost)| format!(" (the camera reported {got} received, {lost} lost)")).unwrap_or_default();
    bc.close().await;
    match ended {
        Ok(()) => info!(client = %label, stream = %name, "talk ended, {packets} packets to the camera{received}"),
        Err(e) => {
            info!(client = %label, stream = %name, "talk ended after {packets} packets{received}: {e:#}");
            let _ = send(&mut wr, END, 0, 0, format!("{e:#}").as_bytes()).await;
        }
    }
    Ok(())
}

/// `MOTION <stream>`: the stream's motion now and at each change; motion stays on 10 s after the
/// last moving object (as HomeKit's sensor does), so one walk past is one push.
async fn follow_motion(
    mut rd: BufReader<OwnedReadHalf>,
    mut wr: OwnedWriteHalf,
    motion: &crate::motion::Motion,
    label: &str,
    name: &str,
    boxes: bool,
) -> std::io::Result<()> {
    const HOLD: Duration = Duration::from_secs(10);
    info!(client = %label, stream = %name, "connector follows motion");
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    let mut last_hit: Option<tokio::time::Instant> = None;
    let mut sent: Option<Vec<u8>> = None;
    let mut buf = [0u8; 64];
    loop {
        tokio::select! {
            n = rd.read(&mut buf) => {
                if n.unwrap_or(0) == 0 {
                    info!(client = %label, stream = %name, "connector stopped following motion");
                    return Ok(());
                }
            }
            _ = tick.tick() => {
                let reply = motion.query(name);
                let now = tokio::time::Instant::now();
                if reply.is_some_and(|r| r.motion) {
                    last_hit = Some(now);
                }
                let state: &'static [u8] = match reply {
                    None => b"none",
                    Some(_) if last_hit.is_some_and(|t| now.duration_since(t) < HOLD) => b"on",
                    Some(_) => b"off",
                };
                let mut body = state.to_vec();
                if boxes && state == b"on" {
                    let list: Vec<String> = motion
                        .moving_boxes(name)
                        .iter()
                        .map(|b| format!("{:.3},{:.3},{:.3},{:.3}", b[0], b[1], b[2], b[3]))
                        .collect();
                    if !list.is_empty() {
                        body.push(b' ');
                        body.extend_from_slice(list.join(";").as_bytes());
                    }
                }
                if sent.as_ref() != Some(&body) {
                    send(&mut wr, MOTION, 0, 0, &body).await?;
                    sent = Some(body);
                }
            }
        }
    }
}

/// `SNAP <width> <quality>`: width 0 (the camera's size) and quality 70 unless given.
fn snap_args(cmd: &str) -> (u32, u8) {
    let mut it = cmd.split_whitespace().skip(1);
    let width = it.next().and_then(|w| w.parse().ok()).unwrap_or(0u32).min(8192);
    let quality = it.next().and_then(|q| q.parse().ok()).unwrap_or(70u8).clamp(1, 100);
    (width, quality)
}

/// Sends one hub item to the connector if it is a frame of its track. Video
/// goes as Annex-B and starts at a key frame; audio (`raw`) goes as it is.
#[allow(clippy::too_many_arguments)]
async fn forward(
    wr: &mut (impl AsyncWriteExt + Unpin),
    item: &Item,
    track: usize,
    raw: bool,
    need_key: &mut bool,
    clock: &mut Clock,
    out: &mut Vec<u8>,
    sub: &Option<Subscription>,
) -> std::io::Result<()> {
    let Item::Frame { track: t, timestamp, key, data } = item else { return Ok(()) };
    if *t != track || (*need_key && !key) {
        return Ok(());
    }
    *need_key = false;
    out.clear();
    if raw {
        out.extend_from_slice(data);
    } else {
        for nal in crate::rtp::nal_units(data) {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
    }
    if let Some(c) = sub {
        c.client.frames.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        c.client.bytes.fetch_add(out.len() as u64, std::sync::atomic::Ordering::Relaxed);
        c.client.playing.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    send(wr, FRAME, *key as u8, clock.map(*timestamp), out).await
}

/// Maps RTP time (`rate` Hz: 90 kHz video, the sample rate for audio) to µs
/// on CLOCK_MONOTONIC_RAW, the clock connectors use for their RTCP sender reports.
/// The first frame is "now". A connector lines audio up with video by itself.
struct Clock {
    rate: i64,
    base: Option<(i64, u32)>,
    last: u32,
    ext: i64,
}

impl Default for Clock {
    fn default() -> Self {
        Self::new(90_000)
    }
}

impl Clock {
    fn new(rate: u32) -> Self {
        Self { rate: rate.max(1) as i64, base: None, last: 0, ext: 0 }
    }

    fn map(&mut self, rtp: u32) -> i64 {
        let Some((base_us, _)) = self.base else {
            self.base = Some((monotonic_raw_us(), rtp));
            self.last = rtp;
            self.ext = 0;
            return self.base.unwrap().0;
        };
        self.ext += rtp.wrapping_sub(self.last) as i32 as i64;
        self.last = rtp;
        base_us + self.ext * 1_000_000 / self.rate
    }
}

#[cfg(unix)]
fn monotonic_raw_us() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: a valid pointer to a timespec on the stack.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut ts) };
    ts.tv_sec * 1_000_000 + ts.tv_nsec / 1000
}

/// No CLOCK_MONOTONIC_RAW: time since umfula started (only the steps between timestamps matter).
#[cfg(not(unix))]
fn monotonic_raw_us() -> i64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_micros() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_follows_rtp_and_wraps() {
        let mut c = Clock::default();
        let start = u32::MAX - 8999;
        let t0 = c.map(start);
        assert_eq!(c.map(start.wrapping_add(9000)), t0 + 100_000, "wraps past u32::MAX");
        assert_eq!(c.map(start.wrapping_add(18000)), t0 + 200_000);
        assert_eq!(c.map(start.wrapping_add(9000)), t0 + 100_000, "a late frame maps back");
    }

    #[test]
    fn audio_clock_uses_the_sample_rate() {
        let mut c = Clock::new(16_000);
        let t0 = c.map(1000);
        assert_eq!(c.map(1000 + 1024), t0 + 64_000, "one AAC frame at 16 kHz is 64 ms");
    }

    #[test]
    fn audio_specific_config() {
        let f = "profile-level-id=1;mode=AAC-hbr;sizelength=13;indexlength=3;indexdeltalength=3;config=1408";
        assert_eq!(asc(f), Some((2, 16000, 1)));
        assert_eq!(asc("config=1210"), Some((2, 44100, 2)));
        assert_eq!(asc("mode=AAC-hbr"), None);
    }

    #[test]
    fn opus_is_described_without_converting() {
        use crate::hub::Track;
        let t = |media: &str, codec, rtpmap: &str| Track {
            media: media.into(),
            codec,
            payload_type: 96,
            clock_rate: 48_000,
            rtpmap: Some(rtpmap.into()),
            fmtp: None,
        };
        let with = StreamInfo { tracks: vec![t("video", Codec::H264, "H264/90000"), t("audio", Codec::Aac, "MPEG4-GENERIC/16000/1")] };
        let (_, line, rate) = describe_opus(&with).unwrap();
        assert_eq!((line.as_str(), rate), ("codec=opus rate=48000 channels=1\n", 48_000));
        let without = StreamInfo { tracks: vec![t("video", Codec::H264, "H264/90000")] };
        assert!(describe_opus(&without).is_none());
        assert!(is_opus(&t("audio", Codec::Passthrough, "opus/48000/2")));
    }

    #[test]
    fn snap_arguments() {
        assert_eq!(snap_args("SNAP"), (0, 70));
        assert_eq!(snap_args("SNAP 640 55"), (640, 55));
        assert_eq!(snap_args("SNAP 99999 0"), (8192, 1));
        assert_eq!(snap_args("SNAP x y"), (0, 70));
    }

    #[test]
    fn header_layout() {
        let h = header(FRAME, 1, 0x0102_0304, -2);
        assert_eq!(&h[..8], &[2, 1, 0, 0, 1, 2, 3, 4]);
        assert_eq!(i64::from_be_bytes(h[8..].try_into().unwrap()), -2);
    }
}
