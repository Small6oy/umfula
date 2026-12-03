//! The RTSP server side: clients connect here and play a stream from the hub.
//!
//! One task per connection. Media goes out over the RTSP connection itself
//! (TCP interleaved); a UDP request is answered with 461 so the client falls
//! back to TCP.
//!
//! Talk: a client that asks for the ONVIF backchannel (DESCRIBE with
//! `Require: www.onvif.org/ver20/backchannel`) gets the camera's own
//! backchannel track (the codecs the camera lists, `sendonly`) after the
//! stream's tracks. RTP it sends on that track goes to the camera unchanged
//! (`talk.rs`); the camera's backchannel opens on the first packet.
//!
//! The request flow follows xiu's `protocol/rtsp/src/session/server_session.rs`
//! (https://github.com/harlanc/xiu, MIT) as a reference; the code is new.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, bail};
use bytes::{Buf, BytesMut};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, info};

use crate::config::RtspConfig;
use crate::hub::{Hub, Item, StreamInfo, Subscription};
use crate::rtp::Packetizer;
use crate::sdp;

const MAX_REQUEST: usize = 64 * 1024;
const SERVER: &str = concat!("umfula/", env!("CARGO_PKG_VERSION"));

pub async fn serve(cfg: RtspConfig, hub: Arc<Hub>) -> anyhow::Result<()> {
    let listener = TcpListener::bind(&cfg.listen)
        .await
        .with_context(|| format!("RTSP: cannot listen on {}", cfg.listen))?;
    info!("RTSP listening on {}", cfg.listen);
    let write_timeout = Duration::from_secs(cfg.write_timeout_secs.max(1));
    loop {
        let (socket, peer) = listener.accept().await?;
        let hub = hub.clone();
        tokio::spawn(async move {
            let _ = socket.set_nodelay(true);
            let mut conn = Conn::new(hub, peer, write_timeout);
            let result = conn.run(socket).await;
            let stream = conn.sub.as_ref().map(|s| s.stream.name.as_str()).unwrap_or("-");
            match result {
                Ok(()) => info!(%peer, stream, "client closed"),
                Err(e) => info!(%peer, stream, "client dropped: {e:#}"),
            }
        });
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Request {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Message {
    Request(Request),
    /// Interleaved data from the client: receiver reports (ignored), or talk on the backchannel track.
    Interleaved { channel: u8, data: Vec<u8> },
}

/// Takes one complete message off the front of `buf`, if there is one.
fn parse_message(buf: &mut BytesMut) -> anyhow::Result<Option<Message>> {
    // Stray line ends between requests are harmless.
    while matches!(buf.first(), Some(b'\r' | b'\n')) {
        buf.advance(1);
    }
    if buf.is_empty() {
        return Ok(None);
    }
    if buf[0] == b'$' {
        if buf.len() < 4 {
            return Ok(None);
        }
        let len = 4 + usize::from(u16::from_be_bytes([buf[2], buf[3]]));
        if buf.len() < len {
            return Ok(None);
        }
        let channel = buf[1];
        let data = buf[4..len].to_vec();
        buf.advance(len);
        return Ok(Some(Message::Interleaved { channel, data }));
    }
    let Some(head_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        if buf.len() > MAX_REQUEST {
            bail!("request too large");
        }
        return Ok(None);
    };
    let head = std::str::from_utf8(&buf[..head_end]).context("request is not text")?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split_ascii_whitespace();
    let (Some(method), Some(url), Some(version)) = (first.next(), first.next(), first.next())
    else {
        bail!("malformed request line");
    };
    if !version.starts_with("RTSP/") {
        bail!("not an RTSP request");
    }
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let req = Request {
        method: method.to_ascii_uppercase(),
        url: url.to_string(),
        headers,
    };
    let body_len: usize = req
        .header("Content-Length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if body_len > MAX_REQUEST {
        bail!("request body too large");
    }
    let total = head_end + 4 + body_len;
    if buf.len() < total {
        return Ok(None);
    }
    buf.advance(total);
    Ok(Some(Message::Request(req)))
}

/// Splits a request URL into the stream name and, for SETUP, the track.
/// `rtsp://host:8554/front/trackID=1?x=y` -> (`front`, Some(1)).
fn parse_target(url: &str) -> (String, Option<usize>) {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let path = rest.split_once('/').map(|(_, p)| p).unwrap_or("");
    let path = path.split(['?', '#']).next().unwrap_or("");
    let mut name = String::new();
    let mut track = None;
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        if let Some(n) = seg.strip_prefix("trackID=") {
            track = n.parse().ok();
        } else if name.is_empty() {
            name = seg.to_string();
        }
    }
    (name, track)
}

/// The added client a play URL names: `rtsp://host/front?client=1a2b3c4d`.
/// Only short ids of letters and digits are taken.
fn parse_client_tag(url: &str) -> Option<String> {
    let query = url.split_once('?')?.1.split('#').next()?;
    let id = query.split('&').find_map(|kv| kv.strip_prefix("client="))?;
    // Some players add the track to the end of the whole URL.
    let id = id.split('/').next()?;
    (!id.is_empty() && id.len() <= 32 && id.chars().all(|c| c.is_ascii_alphanumeric()))
        .then(|| id.to_string())
}

/// Channel pair from a `Transport` header, or `None` when the client did not
/// ask for TCP interleaved.
fn parse_interleaved(transport: &str, default: (u8, u8)) -> Option<(u8, u8)> {
    for option in transport.split(',') {
        let mut parts = option.split(';').map(str::trim);
        let Some(proto) = parts.next() else { continue };
        if !proto.eq_ignore_ascii_case("RTP/AVP/TCP") {
            continue;
        }
        let channels = parts
            .find_map(|p| p.strip_prefix("interleaved="))
            .and_then(|v| {
                let (a, b) = v.split_once('-')?;
                Some((a.parse().ok()?, b.parse().ok()?))
            });
        return Some(channels.unwrap_or(default));
    }
    None
}

/// The backchannel track a client was offered, and once set up, its channel and talker.
struct Backchannel {
    /// Its track number: after the stream's own tracks.
    track: usize,
    source: String,
    channel: Option<u8>,
    talker: Option<crate::talk::Talker>,
}

/// The SDP lines of the backchannel track.
fn backchannel_sdp(track: usize, codecs: &[(u8, String)]) -> String {
    let pts: Vec<String> = codecs.iter().map(|(pt, _)| pt.to_string()).collect();
    let mut m = format!("m=audio 0 RTP/AVP {}\r\na=control:trackID={track}\r\n", pts.join(" "));
    for (pt, rtpmap) in codecs {
        m.push_str(&format!("a=rtpmap:{pt} {rtpmap}\r\n"));
    }
    m.push_str("a=sendonly\r\n");
    m
}

struct TrackOut {
    rtp_channel: u8,
    rtcp_channel: u8,
    packetizer: Packetizer,
}

struct Conn {
    hub: Arc<Hub>,
    peer: SocketAddr,
    write_timeout: Duration,
    session_id: String,
    sub: Option<Subscription>,
    /// The stream name the client asked for (its subscription may be a conversion of it).
    asked: Option<String>,
    info: Option<Arc<StreamInfo>>,
    tracks: Vec<Option<TrackOut>>,
    playing: bool,
    /// Video is held back until a key frame (at start and after lost frames).
    need_key: bool,
    /// Cached frames since the last key frame, sent right after the PLAY reply.
    backlog: Vec<Arc<Item>>,
    out: Vec<u8>,
    backchannel: Option<Backchannel>,
    /// When something was last written to the client, and when the last media frame came.
    last_write: tokio::time::Instant,
    last_frame: tokio::time::Instant,
}

/// Silence after which a playing client gets an RTCP keepalive (and again at this interval).
const KEEPALIVE: Duration = Duration::from_secs(2);

enum Flow {
    Continue,
    Close,
}

enum Event {
    Read(usize),
    Item(Result<Arc<Item>, RecvError>),
    TracksChanged,
    Kicked,
    Keepalive,
}

impl Conn {
    fn new(hub: Arc<Hub>, peer: SocketAddr, write_timeout: Duration) -> Self {
        Self {
            hub,
            peer,
            write_timeout,
            session_id: format!("{:016x}", rand::random::<u64>()),
            sub: None,
            asked: None,
            info: None,
            tracks: Vec::new(),
            playing: false,
            need_key: true,
            backlog: Vec::new(),
            out: Vec::with_capacity(64 * 1024),
            backchannel: None,
            last_write: tokio::time::Instant::now(),
            last_frame: tokio::time::Instant::now(),
        }
    }

    async fn run(&mut self, socket: TcpStream) -> anyhow::Result<()> {
        let (mut rd, mut wr) = socket.into_split();
        let mut buf = BytesMut::with_capacity(4096);
        loop {
            while let Some(msg) = parse_message(&mut buf)? {
                match msg {
                    Message::Request(req) => {
                        if let Flow::Close = self.handle(&req, &mut wr).await? {
                            return Ok(());
                        }
                    }
                    Message::Interleaved { channel, data } => self.talk(channel, data),
                }
            }
            for item in std::mem::take(&mut self.backlog) {
                self.send(&item, &mut wr).await?;
            }
            if !self.playing {
                // Before PLAY a client has a minute to say something.
                let n = tokio::time::timeout(Duration::from_secs(60), rd.read_buf(&mut buf))
                    .await
                    .context("idle before PLAY")??;
                if n == 0 {
                    return Ok(());
                }
                continue;
            }
            let event = {
                let Some(sub) = self.sub.as_mut() else {
                    bail!("playing without a stream");
                };
                // Keepalives only while the camera may still come back: after the stream's
                // stall time the source counts as lost and the client is let go quiet.
                let window = Duration::from_secs(sub.stream.cfg.stall_secs.max(5) + 5);
                let (last_frame, last_write) = (self.last_frame, self.last_write);
                let keepalive = async move {
                    if last_frame.elapsed() >= window {
                        return std::future::pending().await;
                    }
                    tokio::time::sleep_until(last_write + KEEPALIVE).await
                };
                tokio::select! {
                    n = rd.read_buf(&mut buf) => Event::Read(n?),
                    item = sub.rx.recv() => Event::Item(item),
                    _ = sub.info.changed() => Event::TracksChanged,
                    _ = sub.client.kick.notified() => Event::Kicked,
                    _ = keepalive => Event::Keepalive,
                }
            };
            match event {
                Event::Read(0) => return Ok(()),
                Event::Read(_) => {}
                Event::Item(Ok(item)) => self.send(&item, &mut wr).await?,
                Event::Item(Err(RecvError::Lagged(n))) => {
                    // Too slow for the queue: skip ahead, resume at a key frame.
                    if let Some(sub) = &self.sub {
                        sub.stream.dropped.fetch_add(n, Ordering::Relaxed);
                        sub.client.dropped.fetch_add(n, Ordering::Relaxed);
                    }
                    debug!(peer = %self.peer, "client lagging, dropped {n} items");
                    self.need_key = self.has_video();
                }
                Event::Item(Err(RecvError::Closed)) => bail!("stream ended"),
                Event::TracksChanged => bail!("source changed its tracks"),
                Event::Kicked => bail!("client settings changed on the page"),
                Event::Keepalive => self.keepalive(&mut wr).await?,
            }
        }
    }

    /// An empty RTCP receiver report on each track the client set up.
    async fn keepalive(&mut self, wr: &mut OwnedWriteHalf) -> anyhow::Result<()> {
        self.out.clear();
        for t in self.tracks.iter().flatten() {
            t.packetizer.keepalive(t.rtcp_channel, &mut self.out);
        }
        self.last_write = tokio::time::Instant::now();
        if self.out.is_empty() {
            return Ok(());
        }
        debug!(peer = %self.peer, "source silent: RTCP keepalive");
        tokio::time::timeout(self.write_timeout, wr.write_all(&self.out))
            .await
            .context("client is not reading")??;
        Ok(())
    }

    /// A packet on the backchannel track goes to the camera (its talker starts on the first one).
    fn talk(&mut self, channel: u8, data: Vec<u8>) {
        let Some(bc) = self.backchannel.as_mut() else { return };
        if bc.channel != Some(channel) {
            return;
        }
        let stream = self.asked.clone().unwrap_or_default();
        let peer = self.peer;
        let talker = bc
            .talker
            .get_or_insert_with(|| crate::talk::Talker::start_raw(bc.source.clone(), format!("RTSP {peer}"), stream));
        talker.send(0, data);
    }

    /// The camera behind a stream (a converted stream: its base), when its source is RTSP.
    fn camera_source(&self, name: &str) -> Option<String> {
        let base = crate::convert::split_derived(name).map(|(b, _)| b.to_string()).unwrap_or_else(|| name.to_string());
        let s = self.hub.streams().into_iter().find(|s| s.name == base)?;
        s.cfg.source.starts_with("rtsp://").then(|| s.cfg.source.clone())
    }

    fn has_video(&self) -> bool {
        let Some(info) = &self.info else { return false };
        info.tracks
            .iter()
            .zip(&self.tracks)
            .any(|(t, out)| t.is_video() && out.is_some())
    }

    async fn send(&mut self, item: &Item, wr: &mut OwnedWriteHalf) -> anyhow::Result<()> {
        self.out.clear();
        match item {
            Item::Frame { track, timestamp, key, data } => {
                let is_video = self
                    .info
                    .as_ref()
                    .and_then(|i| i.tracks.get(*track))
                    .is_some_and(|t| t.is_video());
                let Some(Some(t)) = self.tracks.get_mut(*track) else {
                    return Ok(());
                };
                if is_video && self.need_key {
                    if !*key {
                        return Ok(());
                    }
                    self.need_key = false;
                }
                t.packetizer.push(t.rtp_channel, *timestamp, data, &mut self.out);
                self.last_frame = tokio::time::Instant::now();
            }
            Item::SenderReport { track, ntp, timestamp } => {
                let Some(Some(t)) = self.tracks.get(*track) else {
                    return Ok(());
                };
                t.packetizer
                    .sender_report(t.rtcp_channel, *ntp, *timestamp, &mut self.out);
            }
        }
        if self.out.is_empty() {
            return Ok(());
        }
        tokio::time::timeout(self.write_timeout, wr.write_all(&self.out))
            .await
            .context("client is not reading")??;
        self.last_write = tokio::time::Instant::now();
        if let Some(sub) = &self.sub {
            sub.client.bytes.fetch_add(self.out.len() as u64, Ordering::Relaxed);
            if matches!(item, Item::Frame { .. }) {
                sub.client.frames.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// Attaches this connection to the stream a URL names, once.
    async fn attach(
        &mut self,
        name: &str,
        user_agent: &str,
        tag: Option<String>,
        url: &str,
    ) -> Result<(), (u16, &'static str)> {
        if let Some(sub) = &self.sub {
            return if self.asked.as_deref() == Some(name) || sub.stream.name == name {
                Ok(())
            } else {
                Err((400, "Bad Request"))
            };
        }
        // What the client gets: a format in the URL (`cam@h265` or
        // `?video=h265`), else what was set for it on the page (for this
        // stream, else for all its streams), else the
        // stream as it is.
        let query = url.split_once('?').map(|(_, q)| q.split('#').next().unwrap_or("")).unwrap_or("");
        let (base, want) = match crate::convert::split_derived(name) {
            Some((base, Ok(w))) => (base.to_string(), w),
            Some((_, Err(_))) => return Err((404, "Not Found")),
            None => match crate::convert::Want::from_query(query) {
                Some(Ok(w)) => (name.to_string(), w),
                Some(Err(_)) => return Err((400, "Bad Request")),
                None => (name.to_string(), self.hub.want_for(tag.as_deref(), self.peer.ip(), user_agent, name)),
            },
        };
        if !self.hub.contains(&base) {
            return Err((404, "Not Found"));
        }
        let mut sub = self
            .hub
            .subscribe_want(&base, &want, self.peer, user_agent)
            .await
            .ok_or((404, "Not Found"))?;
        self.asked = Some(name.to_string());
        if let Some(tag) = tag {
            let _ = sub.client.tag.set(tag);
        }
        let wait = Duration::from_secs(sub.stream.cfg.stall_secs.max(5) + 5);
        let info = sub
            .wait_info(wait)
            .await
            .ok_or((503, "Service Unavailable"))?;
        // Any later change of the tracks ends this client.
        sub.info.mark_unchanged();
        self.tracks = info.tracks.iter().map(|_| None).collect();
        self.info = Some(info);
        self.sub = Some(sub);
        Ok(())
    }

    async fn handle(&mut self, req: &Request, wr: &mut OwnedWriteHalf) -> anyhow::Result<Flow> {
        let cseq = req.header("CSeq").unwrap_or("0").to_string();
        let (name, track) = parse_target(&req.url);
        debug!(peer = %self.peer, "{} {}", req.method, name);
        let mut extra: Vec<(&str, String)> = Vec::new();
        let mut body = String::new();
        let mut flow = Flow::Continue;
        let mut status = (200, "OK");
        match req.method.as_str() {
            "OPTIONS" => extra.push((
                "Public",
                "OPTIONS, DESCRIBE, SETUP, PLAY, PAUSE, TEARDOWN, GET_PARAMETER, SET_PARAMETER"
                    .into(),
            )),
            "DESCRIBE" => match self
                .attach(&name, req.header("User-Agent").unwrap_or(""), parse_client_tag(&req.url), &req.url)
                .await
            {
                Ok(()) => {
                    let info = self.info.as_ref().expect("attached");
                    body = sdp::build(&name, info);
                    let wants_talk = req.header("Require").is_some_and(|r| r.contains("www.onvif.org/ver20/backchannel"));
                    if wants_talk && self.backchannel.is_none() {
                        let tracks = info.tracks.len();
                        // Without a backchannel at the camera the client gets the stream alone, as if it had not asked.
                        if let Some(source) = self.camera_source(&name) {
                            match crate::talk::probe(&source).await {
                                Ok(codecs) => {
                                    if !body.ends_with("\r\n") {
                                        body.push_str("\r\n");
                                    }
                                    body.push_str(&backchannel_sdp(tracks, &codecs));
                                    info!(peer = %self.peer, stream = %name, "backchannel offered: {}", codecs.iter().map(|c| c.1.as_str()).collect::<Vec<_>>().join(", "));
                                    self.backchannel = Some(Backchannel { track: tracks, source, channel: None, talker: None });
                                }
                                Err(e) => debug!(peer = %self.peer, stream = %name, "no backchannel: {e:#}"),
                            }
                        }
                    }
                    let base = req.url.split(['?', '#']).next().unwrap_or(&req.url);
                    extra.push(("Content-Base", format!("{}/", base.trim_end_matches('/'))));
                    extra.push(("Content-Type", "application/sdp".into()));
                    info!(peer = %self.peer, stream = %name, "client connected");
                }
                Err(e) => status = e,
            },
            "SETUP" if track.is_some() && self.backchannel.as_ref().is_some_and(|b| Some(b.track) == track) => {
                let t = track.unwrap_or(0);
                let default = ((t * 2) as u8, (t * 2 + 1) as u8);
                status = match req.header("Transport").and_then(|tr| parse_interleaved(tr, default)) {
                    Some((rtp, rtcp)) => {
                        if let Some(bc) = self.backchannel.as_mut() {
                            bc.channel = Some(rtp);
                        }
                        extra.push(("Transport", format!("RTP/AVP/TCP;unicast;interleaved={rtp}-{rtcp}")));
                        extra.push(("Session", format!("{};timeout=60", self.session_id)));
                        (200, "OK")
                    }
                    None => (461, "Unsupported Transport"),
                };
            }
            "SETUP" => {
                status = match self.setup(&name, track, req).await {
                    Ok(transport) => {
                        extra.push(("Transport", transport));
                        extra.push(("Session", format!("{};timeout=60", self.session_id)));
                        (200, "OK")
                    }
                    Err(e) => e,
                }
            }
            "PLAY" => {
                let talk_only = self.backchannel.as_ref().is_some_and(|b| b.channel.is_some());
                if self.tracks.iter().any(Option::is_some) || talk_only {
                    self.playing = true;
                    self.need_key = self.has_video();
                    if let Some(sub) = &self.sub {
                        sub.client.playing.store(true, Ordering::Relaxed);
                    }
                    // Start from the last key frame if it is cached, else
                    // from live; never from what queued up during setup.
                    if let Some(sub) = self.sub.as_mut() {
                        self.backlog = sub.start_live();
                    }
                    extra.push(("Session", self.session_id.clone()));
                    extra.push(("Range", "npt=0.000-".into()));
                } else {
                    status = (455, "Method Not Valid in This State");
                }
            }
            "PAUSE" => {
                self.playing = false;
                if let Some(sub) = &self.sub {
                    sub.client.playing.store(false, Ordering::Relaxed);
                }
                extra.push(("Session", self.session_id.clone()));
            }
            "GET_PARAMETER" | "SET_PARAMETER" => {
                extra.push(("Session", self.session_id.clone()));
            }
            "TEARDOWN" => flow = Flow::Close,
            _ => status = (501, "Not Implemented"),
        }

        let mut resp = format!(
            "RTSP/1.0 {} {}\r\nCSeq: {}\r\nServer: {}\r\n",
            status.0, status.1, cseq, SERVER
        );
        for (k, v) in &extra {
            resp.push_str(&format!("{k}: {v}\r\n"));
        }
        if !body.is_empty() {
            resp.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        resp.push_str("\r\n");
        resp.push_str(&body);
        tokio::time::timeout(self.write_timeout, wr.write_all(resp.as_bytes()))
            .await
            .context("client is not reading")??;
        Ok(flow)
    }

    async fn setup(
        &mut self,
        name: &str,
        track: Option<usize>,
        req: &Request,
    ) -> Result<String, (u16, &'static str)> {
        self.attach(name, req.header("User-Agent").unwrap_or(""), parse_client_tag(&req.url), &req.url)
            .await?;
        let info = self.info.clone().ok_or((500, "Internal Server Error"))?;
        // A single-track stream may be set up without a track in the URL.
        let track = match track {
            Some(t) => t,
            None if info.tracks.len() == 1 => 0,
            None => return Err((400, "Bad Request")),
        };
        let desc = info.tracks.get(track).ok_or((404, "Not Found"))?;
        let default = ((track * 2) as u8, (track * 2 + 1) as u8);
        let (rtp_channel, rtcp_channel) = req
            .header("Transport")
            .and_then(|t| parse_interleaved(t, default))
            .ok_or((461, "Unsupported Transport"))?;
        let packetizer = Packetizer::new(desc.codec, desc.payload_type);
        let transport = format!(
            "RTP/AVP/TCP;unicast;interleaved={}-{};ssrc={:08X}",
            rtp_channel,
            rtcp_channel,
            packetizer.ssrc()
        );
        self.tracks[track] = Some(TrackOut {
            rtp_channel,
            rtcp_channel,
            packetizer,
        });
        Ok(transport)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_targets() {
        assert_eq!(parse_target("rtsp://h:8554/front"), ("front".into(), None));
        assert_eq!(parse_target("rtsp://h:8554/front/"), ("front".into(), None));
        assert_eq!(
            parse_target("rtsp://h:8554/front/trackID=1?a=b"),
            ("front".into(), Some(1))
        );
        assert_eq!(parse_target("rtsp://h:8554"), (String::new(), None));
        assert_eq!(parse_target("*"), (String::new(), None));
    }

    #[test]
    fn parses_client_tags() {
        assert_eq!(parse_client_tag("rtsp://h:8554/front?client=1a2b3c4d"), Some("1a2b3c4d".into()));
        assert_eq!(parse_client_tag("rtsp://h/front?x=1&client=ab12/trackID=0"), Some("ab12".into()));
        assert_eq!(parse_client_tag("rtsp://h/front"), None);
        assert_eq!(parse_client_tag("rtsp://h/front?client="), None);
        assert_eq!(parse_client_tag("rtsp://h/front?client=a%20b"), None);
    }

    #[test]
    fn parses_transport() {
        assert_eq!(
            parse_interleaved("RTP/AVP/TCP;unicast;interleaved=4-5", (0, 1)),
            Some((4, 5))
        );
        assert_eq!(parse_interleaved("RTP/AVP/TCP;unicast", (2, 3)), Some((2, 3)));
        assert_eq!(parse_interleaved("RTP/AVP;unicast;client_port=5000-5001", (0, 1)), None);
        assert_eq!(
            parse_interleaved(
                "RTP/AVP;unicast;client_port=5000-5001,RTP/AVP/TCP;unicast;interleaved=0-1",
                (8, 9)
            ),
            Some((0, 1))
        );
    }

    #[test]
    fn parses_requests_incrementally() {
        let full = b"OPTIONS rtsp://h/front RTSP/1.0\r\nCSeq: 1\r\nUser-Agent: t\r\n\r\n$\x01\x00\x02ab\
SET_PARAMETER rtsp://h/front RTSP/1.0\r\ncseq: 2\r\nContent-Length: 3\r\n\r\nxyz";
        let mut buf = BytesMut::new();
        let mut got = Vec::new();
        // Feed one byte at a time: nothing may be parsed early or lost.
        for b in full {
            buf.extend_from_slice(&[*b]);
            while let Some(m) = parse_message(&mut buf).unwrap() {
                got.push(m);
            }
        }
        assert_eq!(got.len(), 3);
        let Message::Request(r) = &got[0] else { panic!() };
        assert_eq!(r.method, "OPTIONS");
        assert_eq!(r.header("cseq"), Some("1"));
        assert_eq!(got[1], Message::Interleaved { channel: 1, data: b"ab".to_vec() });
        let Message::Request(r) = &got[2] else { panic!() };
        assert_eq!(r.method, "SET_PARAMETER");
        assert_eq!(r.header("CSeq"), Some("2"));
        assert!(buf.is_empty());
    }

    #[test]
    fn backchannel_track_in_sdp() {
        let m = backchannel_sdp(2, &[(0, "PCMU/8000".into()), (112, "opus/48000/2".into())]);
        assert_eq!(m, "m=audio 0 RTP/AVP 0 112\r\na=control:trackID=2\r\na=rtpmap:0 PCMU/8000\r\na=rtpmap:112 opus/48000/2\r\na=sendonly\r\n");
        assert_eq!(parse_target("rtsp://h:8594/garage-cam/trackID=2"), ("garage-cam".to_string(), Some(2)));
    }

    #[test]
    fn rejects_non_rtsp() {
        let mut buf = BytesMut::from(&b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"[..]);
        assert!(parse_message(&mut buf).is_err());
    }

    /// Client requests never panic the parser, however mangled.
    #[test]
    fn mangled_requests_never_panic() {
        let mut m = crate::mangle::Mangler::new(0x857);
        let req = b"SETUP rtsp://h:8594/front/trackID=1?client=1a2b RTSP/1.0\r\nCSeq: 3\r\nTransport: RTP/AVP/TCP;unicast;interleaved=2-3\r\nContent-Length: 2\r\n\r\nab$\x01\x00\x02xy";
        for _ in 0..20_000 {
            let mut buf = BytesMut::from(&m.bytes(req)[..]);
            while let Ok(Some(msg)) = parse_message(&mut buf) {
                if let Message::Request(r) = msg {
                    let _ = parse_target(&r.url);
                    let _ = parse_client_tag(&r.url);
                    let _ = r.header("Transport").map(|t| parse_interleaved(t, (0, 1)));
                }
            }
        }
    }
}
