//! Talk: a controller's voice to a camera's speaker over the camera's RTSP backchannel (ONVIF Profile T).
//!
//! DESCRIBE with `Require: www.onvif.org/ver20/backchannel` shows the backchannel as an audio track marked
//! `sendonly`; it is set up alone, interleaved on the RTSP connection (`$`, channel 0), and played. The
//! controller's Opus packets go to the camera as they come: Thingino's rsd takes opus/48000/2 and decodes it
//! for the speaker. Nothing is decoded or re-encoded here. When `[motion] frigate` is set and its go2rtc has the
//! stream with a backchannel, the packets go there instead (`frigate_talk.rs`), so the camera gets no new session. One RTSP session per talker, open only while it
//! talks: dropping the [`Backchannel`] ends it (TEARDOWN, then the connection closes).
//!
//! RTSP clients of umfula can talk too (`rtsp.rs`): umfula offers the camera's own backchannel track and
//! forwards their RTP packets to the camera unchanged ([`Talker::start_raw`], [`probe`]).

use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::OwnedWriteHalf;

#[cfg(test)]
use crate::rtspc::{param, urlencoding_decode};
use crate::rtspc::{Requests, Session, read_response, resolve, session_id};
use tracing::{debug, info, warn};

const REQUIRE: &str = "www.onvif.org/ver20/backchannel";
const KEEPALIVE: Duration = Duration::from_secs(20);

/// An open backchannel to one camera.
pub struct Backchannel {
    wr: OwnedWriteHalf,
    req: Requests,
    session: String,
    play_url: String,
    pt: u8,
    ssrc: u32,
    seq: u16,
    ts_base: u32,
    first_us: Option<i64>,
    sent: u64,
    last_keepalive: tokio::time::Instant,
    drain: tokio::task::JoinHandle<()>,
    /// The camera's last receiver report: (packets lost, extended highest sequence number received).
    report: std::sync::Arc<std::sync::Mutex<Option<(u32, u32)>>>,
    first_seq: u16,
    /// What the camera offered, for the log: `opus/48000/2 (PT 112)`.
    pub offered: String,
}

/// The backchannel in a DESCRIBE answer: its control URL and its codecs (payload type, rtpmap), as offered.
fn backchannel_codecs(sdp: &str) -> anyhow::Result<(String, Vec<(u8, String)>)> {
    let mut sections: Vec<Vec<&str>> = vec![Vec::new()];
    for l in sdp.lines().map(str::trim) {
        if l.starts_with("m=") {
            sections.push(Vec::new());
        }
        sections.last_mut().unwrap().push(l);
    }
    let track = sections
        .iter()
        .skip(1)
        .find(|s| s[0].starts_with("m=audio") && s.contains(&"a=sendonly"))
        .ok_or_else(|| anyhow!("the camera offers no backchannel"))?;
    let control = track.iter().find_map(|l| l.strip_prefix("a=control:")).ok_or_else(|| anyhow!("the backchannel has no control URL"))?;
    let codecs: Vec<(u8, String)> = track
        .iter()
        .filter_map(|l| l.strip_prefix("a=rtpmap:"))
        .filter_map(|r| r.split_once(' ').and_then(|(pt, c)| Some((pt.parse().ok()?, c.to_string()))))
        .collect();
    if codecs.is_empty() {
        bail!("the camera's backchannel lists no codec");
    }
    Ok((control.to_string(), codecs))
}

/// The backchannel's control URL and its Opus payload type.
#[cfg(test)]
fn backchannel_track(sdp: &str) -> anyhow::Result<(String, u8, String)> {
    let (control, codecs) = backchannel_codecs(sdp)?;
    let (pt, codec) = opus_of(&codecs)?;
    Ok((control, pt, codec))
}

fn opus_of(codecs: &[(u8, String)]) -> anyhow::Result<(u8, String)> {
    codecs
        .iter()
        .find(|(_, c)| c.to_ascii_lowercase().starts_with("opus/48000"))
        .cloned()
        .ok_or_else(|| anyhow!("the camera's backchannel takes no Opus (it offers {})", codecs.iter().map(|c| c.1.as_str()).collect::<Vec<_>>().join(", ")))
}

/// DESCRIBE with the backchannel required: (base URL, backchannel control, its codecs).
async fn describe_backchannel(s: &mut Session) -> anyhow::Result<(String, String, Vec<(u8, String)>)> {
    let describe = s.describe(&[("Require", REQUIRE)]).await?;
    if describe.status == 551 {
        bail!("the camera offers no backchannel (551 Option not supported)");
    }
    if describe.status != 200 {
        bail!("DESCRIBE answered {}", describe.status);
    }
    let base = describe.header("Content-Base").map(str::to_string).unwrap_or_else(|| s.uri.clone());
    let (control, codecs) = backchannel_codecs(&describe.body)?;
    Ok((base, control, codecs))
}

/// How long [`probe`] keeps a camera's answer.
pub const PROBE_TTL: Duration = Duration::from_secs(600);

/// Which backchannel codecs a camera takes, from a DESCRIBE alone (nothing is set up). Remembered for
/// [`PROBE_TTL`] per source, so clients connecting one after another ask the camera once.
pub async fn probe(source: &str) -> anyhow::Result<Vec<(u8, String)>> {
    type Cache = std::collections::HashMap<String, (std::time::Instant, Result<Vec<(u8, String)>, String>)>;
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Cache>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some((at, r)) = cache.lock().unwrap().get(source)
        && at.elapsed() < PROBE_TTL
    {
        return r.clone().map_err(|e| anyhow!(e));
    }
    let r = async {
        let mut s = Session::connect(source).await?;
        let (_, _, codecs) = describe_backchannel(&mut s).await?;
        Ok::<_, anyhow::Error>(codecs)
    }
    .await
    .map_err(|e| format!("{e:#}"));
    cache.lock().unwrap().insert(source.to_string(), (std::time::Instant::now(), r.clone()));
    r.map_err(|e| anyhow!(e))
}

impl Backchannel {
    /// Opens the backchannel of the camera at `source` (an RTSP URL, credentials included) for Opus.
    pub async fn open(source: &str) -> anyhow::Result<Backchannel> {
        Self::open_with(source, true).await
    }

    /// Opens it for packets forwarded as they are ([`Backchannel::forward`]): any codec the camera lists.
    pub async fn open_raw(source: &str) -> anyhow::Result<Backchannel> {
        Self::open_with(source, false).await
    }

    async fn open_with(source: &str, opus: bool) -> anyhow::Result<Backchannel> {
        let mut s = Session::connect(source).await?;
        let (base, control, codecs) = describe_backchannel(&mut s).await?;
        let (pt, offered) = if opus {
            let (pt, codec) = opus_of(&codecs)?;
            (pt, format!("{codec} (PT {pt})"))
        } else {
            (codecs[0].0, codecs.iter().map(|(pt, c)| format!("{c} (PT {pt})")).collect::<Vec<_>>().join(", "))
        };
        let setup_url = resolve(&base, &control);

        let setup = s.call("SETUP", &setup_url, &[("Transport", "RTP/AVP/TCP;unicast;interleaved=0-1"), ("Require", REQUIRE)]).await?;
        if setup.status != 200 {
            bail!("SETUP of the backchannel answered {}", setup.status);
        }
        let session = session_id(&setup).ok_or_else(|| anyhow!("SETUP gave no session"))?;

        let play_url = base.clone();
        let play = s.call("PLAY", &play_url, &[("Session", &session), ("Require", REQUIRE), ("Range", "npt=0.000-")]).await?;
        if play.status != 200 {
            bail!("PLAY of the backchannel answered {}", play.status);
        }
        let Session { mut rd, wr, req, .. } = s;

        // From here the camera only sends receiver reports (kept: they say what arrived) and keep-alive answers.
        let report = std::sync::Arc::new(std::sync::Mutex::new(None));
        let rr = report.clone();
        let drain = tokio::spawn(async move {
            loop {
                let first = match rd.fill_buf().await {
                    Ok([]) | Err(_) => return,
                    Ok(b) => b[0],
                };
                if first == b'$' {
                    let mut h = [0u8; 4];
                    if rd.read_exact(&mut h).await.is_err() {
                        return;
                    }
                    let mut body = vec![0u8; u16::from_be_bytes([h[2], h[3]]) as usize];
                    if rd.read_exact(&mut body).await.is_err() {
                        return;
                    }
                    if h[1] == 1
                        && let Some(r) = receiver_report(&body)
                    {
                        *rr.lock().unwrap() = Some(r);
                    }
                    continue;
                }
                match read_response(&mut rd).await {
                    Ok(r) => debug!("backchannel: answer {}", r.status),
                    Err(e) => {
                        debug!("backchannel: connection ended: {e}");
                        return;
                    }
                }
            }
        });
        let seq: u16 = rand::random();

        Ok(Backchannel {
            wr,
            req,
            session,
            play_url,
            pt,
            ssrc: rand::random(),
            seq,
            first_seq: seq,
            report,
            ts_base: rand::random(),
            first_us: None,
            sent: 0,
            last_keepalive: tokio::time::Instant::now(),
            drain,
            offered,
        })
    }

    /// Sends one Opus packet; `ts_us` is its time in microseconds (any origin, increasing).
    pub async fn send(&mut self, ts_us: i64, opus: &[u8]) -> anyhow::Result<()> {
        if self.drain.is_finished() {
            bail!("the camera closed the backchannel");
        }
        let first = *self.first_us.get_or_insert(ts_us);
        let ts = self.ts_base.wrapping_add((((ts_us - first).max(0) as u64) * 48 / 1000) as u32);
        let marker = self.sent == 0;
        let mut p = Vec::with_capacity(16 + opus.len());
        let len = (12 + opus.len()) as u16;
        p.extend_from_slice(&[b'$', 0]);
        p.extend_from_slice(&len.to_be_bytes());
        p.extend_from_slice(&[0x80, (marker as u8) << 7 | self.pt]);
        p.extend_from_slice(&self.seq.to_be_bytes());
        p.extend_from_slice(&ts.to_be_bytes());
        p.extend_from_slice(&self.ssrc.to_be_bytes());
        p.extend_from_slice(opus);
        self.seq = self.seq.wrapping_add(1);
        self.sent += 1;
        self.wr.write_all(&p).await?;
        if self.last_keepalive.elapsed() >= KEEPALIVE {
            self.keepalive().await?;
        }
        Ok(())
    }

    /// Forwards one RTP packet as it is (an RTSP client's backchannel packet; its payload type is one the
    /// camera listed).
    pub async fn forward(&mut self, rtp: &[u8]) -> anyhow::Result<()> {
        if self.drain.is_finished() {
            bail!("the camera closed the backchannel");
        }
        if rtp.len() < 12 || rtp.len() > u16::MAX as usize {
            return Ok(());
        }
        if self.sent == 0 {
            self.first_seq = u16::from_be_bytes([rtp[2], rtp[3]]);
        }
        let mut p = Vec::with_capacity(4 + rtp.len());
        p.extend_from_slice(&[b'$', 0]);
        p.extend_from_slice(&(rtp.len() as u16).to_be_bytes());
        p.extend_from_slice(rtp);
        self.wr.write_all(&p).await?;
        self.sent += 1;
        if self.last_keepalive.elapsed() >= KEEPALIVE {
            self.keepalive().await?;
        }
        Ok(())
    }

    /// GET_PARAMETER on the session, so the camera does not time it out while someone talks.
    pub async fn keepalive(&mut self) -> anyhow::Result<()> {
        self.last_keepalive = tokio::time::Instant::now();
        let r = self.req.request("GET_PARAMETER", &self.play_url.clone(), &[("Session", &self.session.clone())]);
        self.wr.write_all(r.as_bytes()).await?;
        Ok(())
    }

    /// What the camera says it received: (packets it got, packets lost), from its last receiver report.
    pub fn received(&self) -> Option<(u32, u32)> {
        let (lost, highest) = (*self.report.lock().unwrap())?;
        let got = (highest as u16).wrapping_sub(self.first_seq) as u32 + 1;
        Some((got.saturating_sub(lost), lost))
    }

    /// Ends the session (TEARDOWN) and closes the connection.
    pub async fn close(mut self) {
        let r = self.req.request("TEARDOWN", &self.play_url.clone(), &[("Session", &self.session.clone())]);
        let _ = tokio::time::timeout(Duration::from_secs(2), self.wr.write_all(r.as_bytes())).await;
        let _ = self.wr.shutdown().await;
        self.drain.abort();
    }
}

impl Drop for Backchannel {
    fn drop(&mut self) {
        self.drain.abort();
    }
}

/// Talk that comes and goes within a session (HomeKit sends sound only while the talk button is on): the
/// backchannel opens on the first packet and closes after [`TALK_IDLE`] without one. Dropping every
/// `Talker` ends it.
#[derive(Clone)]
pub struct Talker {
    tx: tokio::sync::mpsc::Sender<(i64, Vec<u8>)>,
}

/// A Talker's packets: Opus to be put in RTP, or RTP packets to forward as they are.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Mode {
    Opus,
    Raw,
}

/// Quiet this long and the camera's backchannel closes; the next packet opens it again.
pub const TALK_IDLE: Duration = Duration::from_secs(3);
/// After the camera refused the backchannel, wait this long before asking again.
const RETRY_AFTER: Duration = Duration::from_secs(30);

impl Talker {
    /// `source` is the camera's RTSP URL; `label` names the client in the log.
    pub fn start(source: String, label: String, stream: String) -> Talker {
        let (tx, rx) = tokio::sync::mpsc::channel(100);
        tokio::spawn(talker(rx, source, label, stream, Mode::Opus));
        Talker { tx }
    }

    /// For whole RTP packets ([`Talker::send`], any timestamp): forwarded to the camera unchanged.
    pub fn start_raw(source: String, label: String, stream: String) -> Talker {
        let (tx, rx) = tokio::sync::mpsc::channel(100);
        tokio::spawn(talker(rx, source, label, stream, Mode::Raw));
        Talker { tx }
    }

    /// One Opus packet; dropped when the camera is not keeping up.
    pub fn send(&self, ts_us: i64, opus: Vec<u8>) {
        let _ = self.tx.try_send((ts_us, opus));
    }
}

/// Where a talker's Opus goes: go2rtc through Frigate, or the camera's own RTSP backchannel.
pub(crate) enum Sink {
    Frigate(crate::frigate_talk::Call),
    Camera(Backchannel),
}

impl Sink {
    /// Talk goes where the video comes from. A source that is go2rtc's stream (see `frigate_talk.rs`) talks through
    /// go2rtc (the camera keeps its one session with go2rtc, and go2rtc takes Opus); this does not fall back to the
    /// source's backchannel, because go2rtc's RTSP side has none that takes Opus. Any other source talks to its own
    /// RTSP backchannel.
    pub(crate) async fn open(mode: Mode, source: &str) -> anyhow::Result<(Sink, String)> {
        if mode == Mode::Opus
            && let Some(base) = crate::frigate_talk::base()
            && let Some(name) = crate::frigate_talk::candidate(source)
            && crate::frigate_talk::is_go2rtc_source(base, &name, source).await
        {
            let c = crate::frigate_talk::Call::open(base, &name).await.context("talk through Frigate")?;
            let offered = c.offered.clone();
            return Ok((Sink::Frigate(c), offered));
        }
        let b = match mode {
            Mode::Opus => Backchannel::open(source).await?,
            Mode::Raw => Backchannel::open_raw(source).await?,
        };
        let offered = format!("the camera's backchannel is open, {}", b.offered);
        Ok((Sink::Camera(b), offered))
    }

    pub(crate) async fn send(&mut self, mode: Mode, ts: i64, packet: &[u8]) -> anyhow::Result<()> {
        match (self, mode) {
            (Sink::Frigate(c), _) => c.send(ts, packet).await,
            (Sink::Camera(b), Mode::Opus) => b.send(ts, packet).await,
            (Sink::Camera(b), Mode::Raw) => b.forward(packet).await,
        }
    }

    /// What the camera (or go2rtc) offered, for the log and the connector.
    pub(crate) fn offered(&self) -> &str {
        match self {
            Sink::Frigate(c) => &c.offered,
            Sink::Camera(b) => &b.offered,
        }
    }

    /// Keeps an idle RTSP session alive (the WebRTC one keeps itself).
    pub(crate) async fn keepalive(&mut self) -> anyhow::Result<()> {
        match self {
            Sink::Frigate(_) => Ok(()),
            Sink::Camera(b) => b.keepalive().await,
        }
    }

    /// Closes it; what the camera reported, for the log.
    pub(crate) async fn close(self) -> String {
        match self {
            Sink::Frigate(c) => {
                c.close().await;
                String::new()
            }
            Sink::Camera(b) => {
                let received = b.received().map(|(got, lost)| format!(" (the camera reported {got} received, {lost} lost)")).unwrap_or_default();
                b.close().await;
                received
            }
        }
    }
}

async fn talker(mut rx: tokio::sync::mpsc::Receiver<(i64, Vec<u8>)>, source: String, label: String, stream: String, mode: Mode) {
    let mut bc: Option<Sink> = None;
    let mut sent = 0u64;
    let mut refused_at: Option<tokio::time::Instant> = None;
    async fn end(bc: Sink, sent: u64, label: &str, stream: &str, why: &str) {
        let received = bc.close().await;
        info!(client = %label, stream = %stream, "talk ended ({why}), {sent} packets to the camera{received}");
    }
    loop {
        let next = match bc {
            Some(_) => match tokio::time::timeout(TALK_IDLE, rx.recv()).await {
                Ok(n) => n,
                Err(_) => {
                    end(bc.take().unwrap(), sent, &label, &stream, "quiet").await;
                    continue;
                }
            },
            None => rx.recv().await,
        };
        let Some((ts, opus)) = next else {
            if let Some(b) = bc.take() {
                end(b, sent, &label, &stream, "the view ended").await;
            }
            return;
        };
        if bc.is_none() {
            if refused_at.is_some_and(|t| t.elapsed() < RETRY_AFTER) {
                continue;
            }
            match Sink::open(mode, &source).await {
                Ok((b, what)) => {
                    info!(client = %label, stream = %stream, "talk: {what}");
                    bc = Some(b);
                    sent = 0;
                }
                Err(e) => {
                    warn!(client = %label, stream = %stream, "talk: {e:#}");
                    refused_at = Some(tokio::time::Instant::now());
                    continue;
                }
            }
        }
        let b = bc.as_mut().unwrap();
        if let Err(e) = b.send(mode, ts, &opus).await {
            end(bc.take().unwrap(), sent, &label, &stream, &format!("{e:#}")).await;
        } else {
            sent += 1;
        }
    }
}

/// An RTCP receiver report (PT 201) with one block: (cumulative packets lost, extended highest sequence).
fn receiver_report(p: &[u8]) -> Option<(u32, u32)> {
    if p.len() < 32 || p[1] != 201 || p[0] & 0x1f == 0 {
        return None;
    }
    let lost = u32::from_be_bytes([0, p[13], p[14], p[15]]);
    let highest = u32::from_be_bytes(p[16..20].try_into().ok()?);
    Some((lost, highest))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SDP: &str = "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=x\r\na=control:*\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=control:video\r\nm=audio 0 RTP/AVP 97\r\na=rtpmap:97 mpeg4-generic/16000/1\r\na=control:audio\r\nm=audio 0 RTP/AVP 0 8 112 113 114\r\na=control:backchannel\r\na=rtpmap:0 PCMU/8000\r\na=rtpmap:8 PCMA/8000\r\na=rtpmap:112 opus/48000/2\r\na=rtpmap:113 MPEG4-GENERIC/16000/1\r\na=rtpmap:114 L16/16000/1\r\na=sendonly\r\n";

    #[test]
    fn finds_the_thingino_backchannel() {
        let (_, all) = backchannel_codecs(SDP).unwrap();
        assert_eq!(all.iter().map(|c| c.0).collect::<Vec<_>>(), vec![0, 8, 112, 113, 114]);
        let (control, pt, codec) = backchannel_track(SDP).unwrap();
        assert_eq!((control.as_str(), pt, codec.as_str()), ("backchannel", 112, "opus/48000/2"));
        assert_eq!(resolve("rtsp://cam:554/ch0/", &control), "rtsp://cam:554/ch0/backchannel");
        assert_eq!(resolve("rtsp://cam:554/ch0", &control), "rtsp://cam:554/ch0/backchannel");
    }

    /// Three seconds of Opus silence to a real camera: `UMFULA_TALK_TEST=rtsp://user:pass@cam/ch0 cargo test -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn silence_to_a_camera() {
        let url = std::env::var("UMFULA_TALK_TEST").expect("UMFULA_TALK_TEST");
        let mut bc = Backchannel::open(&url).await.unwrap();
        eprintln!("open: {}", bc.offered);
        for i in 0..150i64 {
            bc.send(i * 20_000, &[0xf8, 0xff, 0xfe]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_secs(6)).await;
        eprintln!("camera received (got, lost): {:?}", bc.received());
        assert!(bc.received().is_some_and(|(got, _)| got > 100), "no receiver report");
        bc.close().await;
    }

    /// Talk to a real camera while it gets a new viewer (go2rtc 1.10.0 fixed a deadlock there for Tapo):
    /// four seconds of Opus silence on the backchannel, and a short session of its own (PLAY, as a key-frame
    /// ask does) one second in. `UMFULA_TALK_TEST=rtsp://user:pass@cam/ch1 cargo test -- --ignored talk_while`.
    #[tokio::test]
    #[ignore]
    async fn talk_while_a_viewer_opens() {
        let url = std::env::var("UMFULA_TALK_TEST").expect("UMFULA_TALK_TEST");
        let mut bc = Backchannel::open(&url).await.unwrap();
        let viewer = {
            let url = url.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let t = std::time::Instant::now();
                let r = crate::rtspc::play_once(&url).await;
                (r, t.elapsed())
            })
        };
        for i in 0..200i64 {
            bc.send(i * 20_000, &[0xf8, 0xff, 0xfe]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let (r, took) = viewer.await.unwrap();
        eprintln!("viewer session: {r:?} in {took:?}");
        r.unwrap();
        tokio::time::sleep(Duration::from_secs(6)).await;
        eprintln!("camera received (got, lost): {:?}", bc.received());
        assert!(bc.received().is_some_and(|(got, _)| got > 150), "no receiver report");
        bc.close().await;
    }

    #[test]
    fn no_backchannel_and_no_opus() {
        let plain = SDP.split("m=audio 0 RTP/AVP 0 8").next().unwrap();
        assert!(backchannel_track(plain).unwrap_err().to_string().contains("no backchannel"));
        let pcmu_only = "m=audio 0 RTP/AVP 0\r\na=control:bc\r\na=rtpmap:0 PCMU/8000\r\na=sendonly\r\n";
        assert!(backchannel_track(pcmu_only).unwrap_err().to_string().contains("no Opus"));
    }

    /// Parsers of what the camera answers never panic on mangled input.
    #[test]
    fn mangled_answers_never_panic() {
        let mut m = crate::mangle::Mangler::new(0x7a1c);
        let auth = r#"Digest realm="IP Camera", nonce="0a4f113b", algorithm=MD5"#;
        for _ in 0..20_000 {
            let _ = backchannel_track(&m.text(SDP));
            let _ = param(&m.text(auth), ["realm", "nonce", "algorithm"][m.below(3)]);
            let _ = urlencoding_decode(&m.text("pa%73s%20w%C3%A9rd%"));
            let _ = receiver_report(&m.bytes(&[0x81, 201, 0, 7, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
            let _ = resolve(&m.text("rtsp://cam/ch0"), &m.text("backchannel"));
        }
    }

    /// With Frigate configured and go2rtc holding the stream, a source that is the camera itself still talks to the
    /// camera: `UMFULA_TALK_TEST=rtsp://user:pass@cam/ch0 UMFULA_FRIGATE_TEST=http://frigate:5000
    /// UMFULA_TALK_PACKETS=tone.pk cargo test -- --ignored direct_camera` (go2rtc has this camera's stream)
    /// (the packet file is described at `tone_through_frigate`).
    #[tokio::test]
    #[ignore]
    async fn direct_camera_talks_to_the_camera() {
        let url = std::env::var("UMFULA_TALK_TEST").expect("UMFULA_TALK_TEST");
        crate::frigate_talk::configure(Some(&std::env::var("UMFULA_FRIGATE_TEST").expect("UMFULA_FRIGATE_TEST")));
        let data = std::fs::read(std::env::var("UMFULA_TALK_PACKETS").expect("UMFULA_TALK_PACKETS")).unwrap();
        let (mut sink, what) = Sink::open(Mode::Opus, &url).await.unwrap();
        eprintln!("{what}");
        assert!(matches!(sink, Sink::Camera(_)), "went through Frigate: {what}");
        let mut rest = &data[..];
        let mut i = 0i64;
        while rest.len() > 2 {
            let n = u16::from_be_bytes([rest[0], rest[1]]) as usize;
            sink.send(Mode::Opus, i * 20_000, &rest[2..2 + n]).await.unwrap();
            rest = &rest[2 + n..];
            i += 1;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        eprintln!("{}", sink.close().await);
    }
}
