//! Snapshots: one JPEG of a stream, on request (`/snapshot/<stream>.jpg`).
//!
//! umfula does not decode video, so each snapshot runs `umfula-snap` (a
//! small all-Rust helper with pure-Rust H.264/H.265 decoders, see
//! connectors/snap) once: it gets the hub's cached frames since the last key
//! frame and returns the newest picture.
//! Nothing runs between requests. A picture is reused for a couple of
//! seconds, so a page of thumbnails or several controllers asking at once
//! cost one decode.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;
use tracing::debug;

use super::video;
use crate::hub::{Codec, Hub, Item};

/// A picture this fresh is handed out again instead of decoding anew.
const FRESH: Duration = Duration::from_secs(2);
/// How long to wait for the source to answer and send a key frame.
const KEY_WAIT: Duration = Duration::from_secs(12);
/// The helper gets this long per picture.
const DECODE_LIMIT: Duration = Duration::from_secs(10);
/// Decodes at once, across all streams.
const MAX_DECODES: usize = 2;
/// At most this much video goes to the helper: past it, only the key frame.
const MAX_INPUT: usize = 24 << 20;

/// The last picture of one stream at one size, behind a lock that makes
/// concurrent requests share one decode.
type Slot = Arc<tokio::sync::Mutex<Option<(Instant, Bytes)>>>;

pub struct Snapshots {
    hub: Arc<Hub>,
    helper: PathBuf,
    /// One slot per stream, width and quality.
    slots: Mutex<HashMap<(String, u32, u8), Slot>>,
    decodes: Semaphore,
}

/// Why there is no picture, with the HTTP status to answer.
#[derive(Debug)]
pub struct NoPicture(pub u16, pub String);

impl Snapshots {
    pub fn new(hub: Arc<Hub>) -> Arc<Self> {
        Arc::new(Self { hub, helper: helper_path(), slots: Mutex::new(HashMap::new()), decodes: Semaphore::new(MAX_DECODES) })
    }

    pub fn available(&self) -> bool {
        self.helper.is_file()
    }

    /// A JPEG of the stream: `width` 0 keeps the camera's size, `quality` 1-100.
    pub async fn get(&self, stream: &str, width: u32, quality: u8) -> Result<Bytes, NoPicture> {
        if !self.available() {
            return Err(NoPicture(503, "snapshots are not installed in this build (no umfula-snap)".into()));
        }
        if self.hub.get(stream).is_none() {
            return Err(NoPicture(404, format!("no stream {stream}")));
        }
        let slot = self
            .slots
            .lock()
            .unwrap()
            .entry((stream.to_string(), width, quality))
            .or_default()
            .clone();
        let mut slot = slot.lock().await;
        if let Some((at, jpeg)) = slot.as_ref()
            && at.elapsed() < FRESH
        {
            return Ok(jpeg.clone());
        }
        let jpeg = self.take(stream, width, quality).await?;
        *slot = Some((Instant::now(), jpeg.clone()));
        Ok(jpeg)
    }

    async fn take(&self, stream: &str, width: u32, quality: u8) -> Result<Bytes, NoPicture> {
        let started = Instant::now();
        let (codec, input) = self.frames(stream).await?;
        let _permit = self.decodes.acquire().await.map_err(|_| NoPicture(503, "shutting down".into()))?;
        let jpeg = tokio::time::timeout(DECODE_LIMIT, decode(&self.helper, codec, &input, width, quality))
            .await
            .map_err(|_| NoPicture(504, "decoding took too long".into()))??;
        debug!(stream, bytes = jpeg.len(), ms = started.elapsed().as_millis() as u64, "snapshot");
        Ok(jpeg)
    }

    /// The frames to decode, each as a 4-byte length and the frame in
    /// Annex-B: everything since the last key frame from the hub's cache, or
    /// else the next key frame.
    async fn frames(&self, stream: &str) -> Result<(Codec, Vec<u8>), NoPicture> {
        let peer = SocketAddr::from(([127, 0, 0, 1], 0));
        let mut sub = self
            .hub
            .subscribe(stream, peer, "Snapshot")
            .ok_or_else(|| NoPicture(404, format!("no stream {stream}")))?;
        let deadline = tokio::time::Instant::now() + KEY_WAIT;
        let info = match sub.stream.info_now() {
            Some(i) => i,
            None => sub.wait_info(KEY_WAIT).await.ok_or_else(|| NoPicture(504, format!("{stream} did not answer")))?,
        };
        let (vi, track) = video::video_track(&info).ok_or_else(|| NoPicture(415, format!("{stream} has no H.264 or H.265 video")))?;
        let codec = track.codec;
        let params = video::param_sets(track);
        let mut out = Vec::new();
        let mut started = false;
        for item in sub.start_live() {
            if let Item::Frame { track, key, data, .. } = &*item
                && *track == vi
                && (started || *key)
            {
                if out.len() + data.len() > MAX_INPUT {
                    break;
                }
                started = true;
                push_frame(&mut out, &video::annex_b(codec, &params, data, *key));
            }
        }
        if started {
            return Ok((codec, out));
        }
        // Nothing cached (the source was idle, or the cache is off): wait for a key frame.
        loop {
            let item = tokio::time::timeout_at(deadline, sub.rx.recv())
                .await
                .map_err(|_| NoPicture(504, format!("no key frame from {stream} within {KEY_WAIT:?}")))?;
            match item {
                Ok(item) => {
                    if let Item::Frame { track, key: true, data, .. } = &*item
                        && *track == vi
                    {
                        let mut out = Vec::new();
                        push_frame(&mut out, &video::annex_b(codec, &params, data, true));
                        return Ok((codec, out));
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => return Err(NoPicture(502, format!("{stream} ended"))),
            }
        }
    }
}

fn push_frame(out: &mut Vec<u8>, frame: &[u8]) {
    out.extend_from_slice(&(frame.len() as u32).to_be_bytes());
    out.extend_from_slice(frame);
}

async fn decode(helper: &PathBuf, codec: Codec, input: &[u8], width: u32, quality: u8) -> Result<Bytes, NoPicture> {
    let name = if codec == Codec::H265 { "h265" } else { "h264" };
    let mut child = tokio::process::Command::new(helper)
        .args([name, &width.to_string(), &quality.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| NoPicture(500, format!("cannot run umfula-snap: {e}")))?;
    let mut stdin = child.stdin.take().expect("piped");
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let input = input.to_vec();
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(&input).await;
        // Dropping stdin closes it: the helper then decodes what it got.
    });
    let mut jpeg = Vec::new();
    let mut err = String::new();
    let (r, _) = tokio::join!(stdout.read_to_end(&mut jpeg), stderr.read_to_string(&mut err));
    let _ = writer.await;
    let status = child.wait().await.map_err(|e| NoPicture(500, e.to_string()))?;
    if r.is_err() || !status.success() || !jpeg.starts_with(&[0xff, 0xd8]) {
        let why = err.lines().rev().find(|l| l.starts_with("umfula-snap:")).unwrap_or("no picture").trim_start_matches("umfula-snap: ");
        return Err(NoPicture(502, format!("snapshot failed: {why}")));
    }
    Ok(Bytes::from(jpeg))
}

/// `UMFULA_SNAP`, else next to the other connectors in the image.
fn helper_path() -> PathBuf {
    std::env::var_os("UMFULA_SNAP")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/local/libexec/umfula/bin/umfula-snap"))
}
