//! Talk: a controller's voice to a camera's speaker over the camera's RTSP backchannel (ONVIF Profile T).
//!
//! DESCRIBE with `Require: www.onvif.org/ver20/backchannel` shows the backchannel as an audio track marked
//! `sendonly`; it is set up alone, interleaved on the RTSP connection (`$`, channel 0), and played. The
//! controller's Opus packets go to the camera as they come: Thingino's rsd takes opus/48000/2 and decodes it
//! for the speaker. Nothing is decoded or re-encoded here. One RTSP session per talker, open only while it
//! talks: dropping the [`Backchannel`] ends it (TEARDOWN, then the connection closes).

use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use md5::{Digest, Md5};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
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

/// CSeq, the target URL and the credentials (Digest or Basic, as the camera asks).
struct Requests {
    cseq: u32,
    user: String,
    pass: String,
    auth: Option<Auth>,
}

enum Auth {
    Basic,
    Digest { realm: String, nonce: String, opaque: Option<String> },
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

impl Requests {
    fn authorization(&self, method: &str, uri: &str) -> Option<String> {
        match self.auth.as_ref()? {
            Auth::Basic => {
                use base64::Engine;
                let token = base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", self.user, self.pass));
                Some(format!("Basic {token}"))
            }
            Auth::Digest { realm, nonce, opaque } => {
                let ha1 = md5_hex(&format!("{}:{realm}:{}", self.user, self.pass));
                let ha2 = md5_hex(&format!("{method}:{uri}"));
                let response = md5_hex(&format!("{ha1}:{nonce}:{ha2}"));
                let mut h = format!(
                    "Digest username=\"{}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{response}\"",
                    self.user
                );
                if let Some(o) = opaque {
                    h.push_str(&format!(", opaque=\"{o}\""));
                }
                Some(h)
            }
        }
    }

    fn request(&mut self, method: &str, uri: &str, extra: &[(&str, &str)]) -> String {
        self.cseq += 1;
        let mut r = format!("{method} {uri} RTSP/1.0\r\nCSeq: {}\r\nUser-Agent: umfula\r\n", self.cseq);
        for (k, v) in extra {
            r.push_str(&format!("{k}: {v}\r\n"));
        }
        if let Some(a) = self.authorization(method, uri) {
            r.push_str(&format!("Authorization: {a}\r\n"));
        }
        r.push_str("\r\n");
        r
    }
}

fn md5_hex(s: &str) -> String {
    Md5::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// `realm="x", nonce="y"` -> value of `key`.
fn param(h: &str, key: &str) -> Option<String> {
    let i = h.find(&format!("{key}="))? + key.len() + 1;
    let rest = &h[i..];
    Some(match rest.strip_prefix('"') {
        Some(q) => q[..q.find('"')?].to_string(),
        None => rest.split([',', ' ']).next()?.to_string(),
    })
}

async fn read_response(rd: &mut BufReader<OwnedReadHalf>) -> anyhow::Result<Response> {
    let mut line = String::new();
    // Skip interleaved data that may come before the answer.
    loop {
        let buf = rd.fill_buf().await?;
        if buf.is_empty() {
            bail!("the camera closed the connection");
        }
        if buf[0] == b'$' {
            let mut h = [0u8; 4];
            rd.read_exact(&mut h).await?;
            let mut skip = vec![0u8; u16::from_be_bytes([h[2], h[3]]) as usize];
            rd.read_exact(&mut skip).await?;
            continue;
        }
        break;
    }
    rd.read_line(&mut line).await?;
    let status = line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).ok_or_else(|| anyhow!("not an RTSP answer: {line:?}"))?;
    let mut headers = Vec::new();
    loop {
        line.clear();
        if rd.read_line(&mut line).await? == 0 {
            bail!("the camera closed the connection");
        }
        let l = line.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let len = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.parse::<usize>().ok()).unwrap_or(0);
    // Reading only part of a longer body would leave the rest to be taken
    // for the next answer.
    if len > 1 << 20 {
        bail!("the camera's answer is {len} bytes long");
    }
    let mut body = vec![0u8; len];
    rd.read_exact(&mut body).await?;
    Ok(Response { status, headers, body: String::from_utf8_lossy(&body).into_owned() })
}

/// The backchannel in a DESCRIBE answer: (control, Opus payload type).
fn backchannel_track(sdp: &str) -> anyhow::Result<(String, u8, String)> {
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
    let (pt, codec) = codecs
        .iter()
        .find(|(_, c)| c.to_ascii_lowercase().starts_with("opus/48000"))
        .ok_or_else(|| anyhow!("the camera's backchannel takes no Opus (it offers {})", codecs.iter().map(|c| c.1.as_str()).collect::<Vec<_>>().join(", ")))?;
    Ok((control.to_string(), *pt, codec.clone()))
}

/// `control` against the base URL (Content-Base or the request URL).
fn resolve(base: &str, control: &str) -> String {
    if control.starts_with("rtsp://") || control.starts_with("rtsps://") {
        control.to_string()
    } else if base.ends_with('/') {
        format!("{base}{control}")
    } else {
        format!("{base}/{control}")
    }
}

impl Backchannel {
    /// Opens the backchannel of the camera at `source` (an RTSP URL, credentials included).
    pub async fn open(source: &str) -> anyhow::Result<Backchannel> {
        let url = url::Url::parse(source).context("source URL")?;
        if url.scheme() != "rtsp" {
            bail!("talk needs an rtsp:// source");
        }
        let host = url.host_str().ok_or_else(|| anyhow!("source URL has no host"))?.to_string();
        let port = url.port().unwrap_or(554);
        let user = urlencoding_decode(url.username());
        let pass = urlencoding_decode(url.password().unwrap_or(""));
        let mut clean = url.clone();
        let _ = clean.set_username("");
        let _ = clean.set_password(None);
        let uri = clean.to_string();

        let conn = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect((host.as_str(), port)))
            .await
            .map_err(|_| anyhow!("{host}:{port} did not answer"))??;
        conn.set_nodelay(true).ok();
        let (rd, mut wr) = conn.into_split();
        let mut rd = BufReader::new(rd);
        let mut req = Requests { cseq: 0, user, pass, auth: None };

        let step = Duration::from_secs(5);
        let mut describe = None;
        for _ in 0..2 {
            let r = req.request("DESCRIBE", &uri, &[("Accept", "application/sdp"), ("Require", REQUIRE)]);
            wr.write_all(r.as_bytes()).await?;
            let resp = tokio::time::timeout(step, read_response(&mut rd)).await.map_err(|_| anyhow!("DESCRIBE timed out"))??;
            if resp.status == 401 && req.auth.is_none() {
                let www = resp.header("WWW-Authenticate").unwrap_or("").to_string();
                req.auth = Some(if www.to_ascii_lowercase().starts_with("digest") {
                    Auth::Digest {
                        realm: param(&www, "realm").unwrap_or_default(),
                        nonce: param(&www, "nonce").unwrap_or_default(),
                        opaque: param(&www, "opaque"),
                    }
                } else {
                    Auth::Basic
                });
                continue;
            }
            describe = Some(resp);
            break;
        }
        let describe = describe.ok_or_else(|| anyhow!("the camera refused the credentials"))?;
        if describe.status == 551 {
            bail!("the camera offers no backchannel (551 Option not supported)");
        }
        if describe.status != 200 {
            bail!("DESCRIBE answered {}", describe.status);
        }
        let base = describe.header("Content-Base").map(str::to_string).unwrap_or_else(|| uri.clone());
        let (control, pt, codec) = backchannel_track(&describe.body)?;
        let setup_url = resolve(&base, &control);

        let r = req.request(
            "SETUP",
            &setup_url,
            &[("Transport", "RTP/AVP/TCP;unicast;interleaved=0-1"), ("Require", REQUIRE)],
        );
        wr.write_all(r.as_bytes()).await?;
        let setup = tokio::time::timeout(step, read_response(&mut rd)).await.map_err(|_| anyhow!("SETUP timed out"))??;
        if setup.status != 200 {
            bail!("SETUP of the backchannel answered {}", setup.status);
        }
        let session = setup
            .header("Session")
            .map(|s| s.split(';').next().unwrap_or("").trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("SETUP gave no session"))?;

        let play_url = base.clone();
        let r = req.request("PLAY", &play_url, &[("Session", &session), ("Require", REQUIRE), ("Range", "npt=0.000-")]);
        wr.write_all(r.as_bytes()).await?;
        let play = tokio::time::timeout(step, read_response(&mut rd)).await.map_err(|_| anyhow!("PLAY timed out"))??;
        if play.status != 200 {
            bail!("PLAY of the backchannel answered {}", play.status);
        }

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
            offered: format!("{codec} (PT {pt})"),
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

/// Quiet this long and the camera's backchannel closes; the next packet opens it again.
pub const TALK_IDLE: Duration = Duration::from_secs(3);
/// After the camera refused the backchannel, wait this long before asking again.
const RETRY_AFTER: Duration = Duration::from_secs(30);

impl Talker {
    /// `source` is the camera's RTSP URL; `label` names the client in the log.
    pub fn start(source: String, label: String, stream: String) -> Talker {
        let (tx, rx) = tokio::sync::mpsc::channel(100);
        tokio::spawn(talker(rx, source, label, stream));
        Talker { tx }
    }

    /// One Opus packet; dropped when the camera is not keeping up.
    pub fn send(&self, ts_us: i64, opus: Vec<u8>) {
        let _ = self.tx.try_send((ts_us, opus));
    }
}

async fn talker(mut rx: tokio::sync::mpsc::Receiver<(i64, Vec<u8>)>, source: String, label: String, stream: String) {
    let mut bc: Option<Backchannel> = None;
    let mut sent = 0u64;
    let mut refused_at: Option<tokio::time::Instant> = None;
    async fn end(bc: Backchannel, sent: u64, label: &str, stream: &str, why: &str) {
        let received = bc.received().map(|(got, lost)| format!(" (the camera reported {got} received, {lost} lost)")).unwrap_or_default();
        bc.close().await;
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
            match Backchannel::open(&source).await {
                Ok(b) => {
                    info!(client = %label, stream = %stream, "talk: the camera's backchannel is open, {}", b.offered);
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
        if let Err(e) = bc.as_mut().unwrap().send(ts, &opus).await {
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

/// Percent-decoding for the user and password in a URL. Works on bytes, so
/// a `%` in front of a non-ASCII character is kept as it is.
fn urlencoding_decode(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16).map(|v| v as u8);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let (Some(h), Some(l)) = (b.get(i + 1).copied().and_then(hex), b.get(i + 2).copied().and_then(hex))
        {
            out.push(h << 4 | l);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SDP: &str = "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=x\r\na=control:*\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=control:video\r\nm=audio 0 RTP/AVP 97\r\na=rtpmap:97 mpeg4-generic/16000/1\r\na=control:audio\r\nm=audio 0 RTP/AVP 0 8 112 113 114\r\na=control:backchannel\r\na=rtpmap:0 PCMU/8000\r\na=rtpmap:8 PCMA/8000\r\na=rtpmap:112 opus/48000/2\r\na=rtpmap:113 MPEG4-GENERIC/16000/1\r\na=rtpmap:114 L16/16000/1\r\na=sendonly\r\n";

    #[test]
    fn finds_the_thingino_backchannel() {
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

    #[test]
    fn no_backchannel_and_no_opus() {
        let plain = SDP.split("m=audio 0 RTP/AVP 0 8").next().unwrap();
        assert!(backchannel_track(plain).unwrap_err().to_string().contains("no backchannel"));
        let pcmu_only = "m=audio 0 RTP/AVP 0\r\na=control:bc\r\na=rtpmap:0 PCMU/8000\r\na=sendonly\r\n";
        assert!(backchannel_track(pcmu_only).unwrap_err().to_string().contains("no Opus"));
    }

    #[test]
    fn digest_matches_rfc2617_example() {
        // RFC 2617 3.5's credentials, without qop (as RTSP cameras answer): MD5(HA1:nonce:HA2).
        let req = Requests {
            cseq: 0,
            user: "Mufasa".into(),
            pass: "Circle Of Life".into(),
            auth: Some(Auth::Digest { realm: "testrealm@host.com".into(), nonce: "dcd98b7102dd2f0e8b11d0f600bfb0c093".into(), opaque: None }),
        };
        let h = req.authorization("GET", "/dir/index.html").unwrap();
        assert!(h.contains("response=\"670fd8c2df070c60b045671b8b24ff02\""), "{h}");
        assert_eq!(param("Digest realm=\"r\", nonce=\"n1\", stale=FALSE", "nonce").as_deref(), Some("n1"));
        assert_eq!(urlencoding_decode("p%40ss"), "p@ss");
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

    #[test]
    fn percent_decoding() {
        assert_eq!(urlencoding_decode("pa%73s%20w%C3%A9rd"), "pass wérd");
        assert_eq!(urlencoding_decode("100%"), "100%");
        assert_eq!(urlencoding_decode("%zz%4"), "%zz%4");
        assert_eq!(urlencoding_decode("%é1"), "%é1");
        assert_eq!(urlencoding_decode("%1é"), "%1é");
    }
}
