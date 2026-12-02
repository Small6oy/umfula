//! Media socket for connector processes (HomeKit today).
//!
//! A connector reads a stream over a Unix socket instead of RTSP. The
//! protocol is the one `umfula_ring.c` in rhkd speaks:
//!
//! - connector: `OPEN <stream>\n`, umfula answers INFO (or END);
//! - connector, on a connection of its own: `MOTION\n`; umfula answers one
//!   line, rvd's `ivs-status` reply for the client's main stream (see
//!   `motion.rs`), or an empty line when it has no motion source;
//! - connector: `PLAY\n` / `STOP\n` start and stop frames;
//! - connector: `SNAP <width> <quality>\n` asks for one JPEG of the stream
//!   now (width 0 = the camera's size, quality 1-100); umfula answers
//!   PICTURE or NOPICTURE and the connection stays usable;
//! - umfula: messages of a 16-byte header (type u8, flags u8, 0 u16,
//!   length u32 BE, timestamp in µs i64 BE) and a payload.
//!   Type 1 INFO `codec=h264 width=W height=H\n`, 2 FRAME (Annex-B access
//!   unit, flags bit 0 = key frame), 3 END (reason text), 4 PICTURE (a
//!   JPEG), 5 NOPICTURE (reason text).
//!
//! OPEN does not hold the stream: umfula answers from what it knows, and only
//! asks the source when it has never seen it. The stream is subscribed only
//! between PLAY and STOP, so a connector that is idle costs nothing.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, info};

use crate::hub::{Codec, Hub, Item, StreamInfo, Subscription};
use crate::outputs::snapshot::Snapshots;

const INFO: u8 = 1;
const FRAME: u8 = 2;
const END: u8 = 3;
const PICTURE: u8 = 4;
const NOPICTURE: u8 = 5;

/// Serves one connector. `allowed` are the streams it may open; `label` is
/// how its subscriptions appear on the status page. `snapshots` answers
/// SNAP (None: SNAP gets NOPICTURE).
pub async fn serve(
    listener: UnixListener,
    hub: Arc<Hub>,
    allowed: Vec<String>,
    label: String,
    snapshots: Option<Arc<Snapshots>>,
    want: crate::convert::Want,
    motion: Option<Arc<crate::motion::Motion>>,
) {
    loop {
        let Ok((conn, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        let (hub, allowed, label, snapshots, want, motion) =
            (hub.clone(), allowed.clone(), label.clone(), snapshots.clone(), want.clone(), motion.clone());
        tokio::spawn(async move {
            if let Err(e) = handle(conn, &hub, &allowed, &label, snapshots.as_deref(), &want, motion.as_deref()).await {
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

/// The video track and its description line.
fn describe(info: &StreamInfo) -> Option<(usize, String)> {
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
    Some((i, format!("codec={codec} width={w} height={h}\n")))
}

async fn handle(
    conn: UnixStream,
    hub: &Hub,
    allowed: &[String],
    label: &str,
    snapshots: Option<&Snapshots>,
    want: &crate::convert::Want,
    motion: Option<&crate::motion::Motion>,
) -> std::io::Result<()> {
    let (rd, mut wr) = conn.into_split();
    let mut lines = BufReader::new(rd).lines();
    let Some(first) = lines.next_line().await? else { return Ok(()) };
    if first.trim() == "MOTION" {
        let reply = match (motion, allowed.first()) {
            (Some(m), Some(stream)) => m.query(stream).map(|r| r.line()).unwrap_or_default(),
            _ => String::new(),
        };
        return wr.write_all(format!("{reply}\n").as_bytes()).await;
    }
    let Some(name) = first.strip_prefix("OPEN ").map(str::trim) else {
        return send(&mut wr, END, 0, 0, b"expected OPEN").await;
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
    let Some((track, line)) = known.as_deref().and_then(describe) else {
        return send(&mut wr, END, 0, 0, b"no H.264 or H.265 video").await;
    };
    send(&mut wr, INFO, 0, 0, line.as_bytes()).await?;

    let mut sub: Option<Subscription> = None;
    let mut clock = Clock::default();
    let mut need_key = true;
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
                    info!(client = %label, stream = %name, "connector started watching");
                    need_key = true;
                    clock = Clock::default();
                    // Start from the cached key frame (and what followed it), so the picture comes at once.
                    for item in s.start_live() {
                        forward(&mut wr, &item, track, &mut need_key, &mut clock, &mut out, &sub).await?;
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
                    forward(&mut wr, &item, track, &mut need_key, &mut clock, &mut out, &sub).await?;
                }
                Some(Err(RecvError::Lagged(n))) => {
                    if let Some(c) = &sub {
                        c.client.dropped.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                    }
                    need_key = true;
                }
                Some(Err(RecvError::Closed)) | None => {
                    return send(&mut wr, END, 0, 0, b"stream ended").await;
                }
            },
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

/// Sends one hub item to the connector if it is a frame of the video track.
/// Before the first key frame, frames are skipped.
async fn forward(
    wr: &mut (impl AsyncWriteExt + Unpin),
    item: &Item,
    track: usize,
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
    for nal in crate::rtp::nal_units(data) {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    if let Some(c) = sub {
        c.client.frames.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        c.client.bytes.fetch_add(out.len() as u64, std::sync::atomic::Ordering::Relaxed);
        c.client.playing.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    send(wr, FRAME, *key as u8, clock.map(*timestamp), out).await
}

/// Maps 90 kHz RTP time to µs on CLOCK_MONOTONIC_RAW, the clock rhkd uses
/// for its RTCP sender reports. The first frame is "now".
#[derive(Default)]
struct Clock {
    base: Option<(i64, u32)>,
    last: u32,
    ext: i64,
}

impl Clock {
    fn map(&mut self, rtp: u32) -> i64 {
        let Some((base_us, _)) = self.base else {
            self.base = Some((monotonic_raw_us(), rtp));
            self.last = rtp;
            self.ext = 0;
            return self.base.unwrap().0;
        };
        self.ext += rtp.wrapping_sub(self.last) as i32 as i64;
        self.last = rtp;
        base_us + self.ext * 1_000_000 / 90_000
    }
}

fn monotonic_raw_us() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: a valid pointer to a timespec on the stack.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut ts) };
    ts.tv_sec * 1_000_000 + ts.tv_nsec / 1000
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
